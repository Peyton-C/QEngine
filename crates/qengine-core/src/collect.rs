//! Diagnostics for a session, collected into a directory: the serial log, the
//! guest journal, quit-reason history, QMP shutdown and reset events and how
//! QEMU exited.
//!
//! Collection is bounded by its timeout so a caller can always stop the
//! session afterwards, and works on whatever exists: a reservation that never
//! started, a VM that failed half way up, or one that has already exited. What
//! could not be collected is listed with the reason rather than left out.
//!
//! Quit reasons come from what the launcher and systemd logged, never from
//! /tmp/engine-quit-reason alone. Engine writes that file before it quits, and
//! a cancelled prompt can remove it again while Engine stays up, so its state
//! is reported as provisional. The 5.3.0 launcher (/usr/Engine/Scripts/engine)
//! reads the file only after Engine has exited and logs "Engine quit with
//! reason: X", so that line is an exit with its reason. A firmware whose
//! launcher logs nothing of the sort is reported as unsupported, not as a
//! clean run.
//!
//! Quit history is tied to the build and the run it happened in: the build's
//! manifest, the runtime's identity from the session record, and each exit's
//! Engine process. An exit is confirmed only by evidence that the process it
//! names has gone: a later Engine in the same boot, a later start or stop of
//! the unit, the end of the boot, or, on a launcher reviewed to log reasons
//! only after Engine exits, the logged line itself. What the record cannot
//! cover, a boot with no journal or a launcher that logs nothing, is listed.
//! None of this needs MONTERO, so ci-minimal gets the same.
//!
//! All of the launcher's part is Engine's. Another family's application has no
//! such launcher, so its history is what systemd logged about its unit, tied to
//! its own process, and a line of its output is never read as a quit reason.
//!
//! A session resumed from a snapshot shares its boot with its origin, so an
//! event of that boot from before it resumed is marked `origin` and counts
//! against no restored session.
//!
//! identity.json holds the instance's manifest, the guest's copy checked
//! against it, the mods the live Engine registered and the probe's collector,
//! beside the runtime's identity.

use crate::error::{Error, Result};
use crate::guest::{self, GuestApp, GuestProc, SshTarget};
use crate::identity;
use crate::instance::Repo;
use crate::restore::ClockStep;
use crate::session::{self, Record};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One thing the launcher or systemd said about the application ending or
/// restarting.
#[derive(Debug, Clone, Serialize)]
pub struct QuitEvent {
    pub session: String,
    pub boot_id: Option<String>,
    /// The application process this most likely ended: the last one a probe saw
    /// start before it in the same boot. Null when no probe saw one.
    pub app_pid: Option<i32>,
    pub app_start_ticks: Option<u64>,
    /// The same process where it is Engine, null on any other family.
    pub engine_pid: Option<i32>,
    pub engine_start_ticks: Option<u64>,
    /// The guest's wall clock when journald stored it, and the boot-relative
    /// clock beside it. Neither is compared with the host's.
    pub at: Option<String>,
    pub clock: &'static str,
    pub monotonic_us: Option<u64>,
    /// launcher: /usr/Engine/Scripts/engine's output. systemd: PID 1 about the unit.
    pub source: &'static str,
    pub kind: &'static str,
    /// The reason as written, unknown and empty strings included.
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    /// The unit's restart counter as of this event in this boot.
    pub restart_count: Option<u32>,
    pub message: String,
    pub cursor: Option<String>,
    /// For an exit: what shows that the process it names has gone.
    /// child_exit_seen, launcher_logged_after_exit, unconfirmed, contradicted
    /// (that process is still the live one) or unattributed (no process
    /// known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<&'static str>,
    /// From before this session's guest was resumed: the origin session's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub origin: bool,
}

/// Releases whose launcher (/usr/Engine/Scripts/engine) has been read and
/// logs "Engine quit with reason" only once Engine has exited.
pub const REVIEWED_LAUNCHERS: &[&str] = &["5.3.0"];

fn is_exit(kind: &str) -> bool {
    matches!(
        kind,
        "quit_reason" | "unknown_reason" | "crash" | "exit_code" | "clean_exit"
    )
}

fn same_boot(a: &str, b: &str) -> bool {
    a.replace('-', "") == b.replace('-', "")
}

/// Mark each exit with what confirms it. `live` is the application a probe sees
/// now and `live_boot` the boot whose processes that probe read completely,
/// when it did; `current_boot` is the boot the guest is in now, which can be
/// known when its processes are not, as after a reboot between two probes.
pub fn confirm(
    events: &mut [QuitEvent],
    r: &Record,
    live: Option<&GuestProc>,
    live_boot: Option<&str>,
    current_boot: Option<&str>,
    reviewed_launcher: bool,
) {
    for i in 0..events.len() {
        if !is_exit(events[i].kind) {
            continue;
        }
        let boot = events[i].boot_id.clone().unwrap_or_default();
        let Some((pid, start)) = events[i]
            .app_pid
            .zip(events[i].app_start_ticks)
            .filter(|_| !boot.is_empty())
        else {
            events[i].confirmation = Some("unattributed");
            continue;
        };
        let still_live = live.is_some_and(|l| l.pid == pid && l.start_ticks == start)
            && live_boot.is_some_and(|b| same_boot(b, &boot));
        let later_app = r
            .app_processes()
            .iter()
            .any(|e| same_boot(&e.boot_id, &boot) && e.start_ticks > start);
        // Later on the boot's own clock, never by wall-clock order, which a
        // clock step in the guest can reverse.
        let mono = events[i].monotonic_us;
        let later_unit = events.iter().any(|e| {
            e.boot_id.as_deref().is_some_and(|b| same_boot(b, &boot))
                && matches!(e.kind, "unit_started" | "unit_stopped" | "main_exited" | "main_killed")
                && e.monotonic_us.zip(mono).is_some_and(|(a, b)| a > b)
        });
        let boot_ended = r
            .boots
            .iter()
            .position(|b| same_boot(&b.boot_id, &boot))
            .is_some_and(|p| p + 1 < r.boots.len())
            || current_boot.or(live_boot).is_some_and(|b| !same_boot(b, &boot));
        // The guest was asked in the same boot and that process is not there.
        let gone_now = live_boot.is_some_and(|b| same_boot(b, &boot)) && !still_live;
        events[i].confirmation = Some(if still_live {
            "contradicted"
        } else if later_app || later_unit || boot_ended || gone_now {
            "child_exit_seen"
        } else if reviewed_launcher && events[i].kind == "quit_reason" {
            "launcher_logged_after_exit"
        } else {
            "unconfirmed"
        });
    }
}

/// What quit history cannot cover for this session, said outright.
pub fn coverage_gaps(
    r: &Record,
    engine: bool,
    events: &[QuitEvent],
    journal: &str,
    stream: bool,
    launcher: Option<&str>,
    release: Option<&str>,
) -> Vec<String> {
    let mut gaps = Vec::new();
    match journal {
        "none" => {
            gaps.push("no guest journal: guest access was never prepared, or the guest could not be asked".into())
        }
        "stream_only" => gaps.push("the guest could not be asked now; only what streamed out is covered".into()),
        "live_truncated" => gaps.push(format!(
            "the guest's journal did not arrive whole in time: its newest entries are {}",
            if stream {
                "covered only as far as they streamed out"
            } else {
                "not covered"
            }
        )),
        _ => {}
    }
    if !stream {
        gaps.push("no journal stream: exits in boots before the current one are not covered".into());
    }
    if let Some(c) = &r.journal_cut {
        gaps.push(format!(
            "the journal stream ended at {}, at its limit with {} bytes: exits from then on are covered only by the running guest's own journal",
            c.at, c.bytes
        ));
    }
    for b in &r.boots {
        let seen = events
            .iter()
            .any(|e| e.boot_id.as_deref().is_some_and(|x| same_boot(x, &b.boot_id)));
        if !seen {
            gaps.push(format!(
                "boot {}: nothing about the unit in the journal collected",
                b.boot_id
            ));
        }
    }
    if !engine {
        gaps.push("only Engine's launcher logs quit reasons; exits are known from systemd alone".into());
        return gaps;
    }
    match launcher {
        Some("logs_quit_reasons") => {}
        Some(l) => gaps.push(format!(
            "the launcher logs no quit reasons ({l}); exits are known from systemd alone"
        )),
        None => gaps.push("the launcher was not checked; whether it logs quit reasons is unknown".into()),
    }
    match release {
        Some(rel) if REVIEWED_LAUNCHERS.contains(&rel) => {}
        Some(rel) => gaps.push(format!(
            "Engine {rel}'s launcher has not been reviewed; logged reasons are reported as written, unconfirmed"
        )),
        None => gaps.push("the firmware release is unknown (no build manifest)".into()),
    }
    gaps
}

/// A journal entry's text, which journald stores as a byte array when it is
/// not valid UTF-8.
fn message(v: &Value) -> String {
    match &v["MESSAGE"] {
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            let bytes: Vec<u8> = a.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => String::new(),
    }
}

fn field_u64(v: &Value, k: &str) -> Option<u64> {
    v[k].as_str().and_then(|s| s.parse().ok())
}

fn realtime(us: u64) -> String {
    session::rfc3339(Duration::from_micros(us))
}

/// What one journal entry says, if it is about the unit ending or restarting.
/// Kind, reason, exit code and signal.
type Classified = (&'static str, Option<String>, Option<i32>, Option<String>);

fn classify(msg: &str, from_systemd: bool) -> Option<Classified> {
    let m = msg.trim();
    if from_systemd {
        if let Some(rest) = m.split("Main process exited, ").nth(1) {
            // code=exited, status=1/FAILURE  or  code=killed, status=11/SEGV
            let status = rest.split("status=").nth(1).unwrap_or("").trim_end_matches('.');
            let (num, name) = status.split_once('/').unwrap_or((status, ""));
            return Some(if rest.starts_with("code=exited") {
                ("main_exited", None, num.parse().ok(), None)
            } else {
                ("main_killed", None, None, Some(format!("SIG{name}")))
            });
        }
        if let Some(n) = m.split("restart counter is at ").nth(1) {
            return Some((
                "restart_scheduled",
                Some(n.trim_end_matches('.').to_string()),
                None,
                None,
            ));
        }
        if m.starts_with("Started ") {
            return Some(("unit_started", None, None, None));
        }
        if m.starts_with("Stopped ") || m.starts_with("Stopping ") {
            return Some(("unit_stopped", None, None, None));
        }
        if m.contains("Failed with result") {
            return Some(("unit_failed", Some(m.to_string()), None, None));
        }
        return None;
    }
    if let Some(r) = m.strip_prefix("Engine quit with reason:") {
        return Some((
            "quit_reason",
            Some(r.strip_prefix(' ').unwrap_or(r).to_string()),
            None,
            None,
        ));
    }
    if let Some(r) = m.strip_prefix("WARNING: Unknown quit reason ") {
        return Some(("unknown_reason", Some(r.trim_matches('"').to_string()), None, None));
    }
    if let Some(sig) = m.strip_prefix("Crash with:") {
        return Some(("crash", None, None, Some(sig.trim().to_string())));
    }
    if let Some(c) = m.strip_prefix("Unknown exit code:") {
        let code = c.trim().trim_start_matches('(').trim_end_matches(')').parse().ok();
        return Some(("exit_code", None, code, None));
    }
    if m.starts_with("Engine exited cleanly without quit reason") {
        return Some(("clean_exit", None, Some(0), None));
    }
    if m == "***** SOFT RESET *****" {
        return Some(("soft_reset", None, None, None));
    }
    for action in [
        "Powering off.",
        "Rebooting.",
        "Rebooting into update mode.",
        "Starting test app.",
        "Starting controller mode.",
        "Switching mux",
    ] {
        if m == action {
            return Some(("launcher_action", Some(m.to_string()), None, None));
        }
    }
    None
}

/// How the launcher's lines that classify() knows begin.
const LAUNCHER_LINES: [&str; 13] = [
    "Engine quit with reason:",
    "WARNING: Unknown quit reason ",
    "Crash with:",
    "Unknown exit code:",
    "Engine exited cleanly without quit reason",
    "\\*\\*\\*\\*\\* SOFT RESET \\*\\*\\*\\*\\*",
    "Powering off\\.",
    "Rebooting\\.",
    "Rebooting into update mode\\.",
    "Starting test app\\.",
    "Starting controller mode\\.",
    "Switching mux",
    // Not one of them: a message with a byte journald does not print is an array
    // of numbers, and any of the others can be in it.
    "[",
];

/// What quit_lines_script ends with, and journalctl's status.
const QUIT_LINES_END: &str = "qengine-journal ";

/// A guest command for the entries of this boot that quit_events reads: systemd's
/// about the unit and, on Engine, its launcher's. Engine logs its own output under
/// the same unit, 152 KB of JSON a second on JP22, so that is left in the guest.
/// With sed, since some of the guests' greps take a line of the journal for binary.
pub fn quit_lines_script(unit: &str, engine: bool) -> String {
    let u = guest::shell_quote(unit);
    let own = if engine {
        format!(" + _SYSTEMD_UNIT={u}")
    } else {
        String::new()
    };
    let mut keep = format!(" -e '/^{QUIT_LINES_END}/{{p;d;}}' -e '/\"_PID\" *: *\"1\"/{{p;d;}}'");
    for l in LAUNCHER_LINES.iter().filter(|_| engine) {
        let start = if *l == "[" { "\\[" } else { &format!("\"[ \\\\tnr]*{l}") };
        keep += &format!(" -e '/\"MESSAGE\" *: *{start}/{{p;d;}}'");
    }
    format!(
        "{{ journalctl -b 0 _PID=1 UNIT={u}{own} -o json --no-pager; echo \"{QUIT_LINES_END}$?\"; }} | sed -n{keep}"
    )
}

/// Whether all that quit_lines_script had to say came back.
pub fn quit_lines_whole(o: &guest::GuestOutput) -> bool {
    o.exit_code == 0 && !o.truncated && o.stdout.lines().last() == Some(&format!("{QUIT_LINES_END}0"))
}

/// Quit events from journal entries (JSON, one per line), in journal order,
/// each kept once by cursor. Only the unit's own output and systemd's lines
/// about it count, and its own output only from Engine's launcher.
pub fn quit_events(r: &Record, unit: &str, engine: bool, lines: &mut dyn Iterator<Item = Value>) -> Vec<QuitEvent> {
    let processes = r.app_processes();
    let inherited = guest::inherited_boot(r).zip(guest::resumed_at_uptime(r));
    let mut seen = BTreeSet::new();
    let mut restarts: std::collections::BTreeMap<String, u32> = Default::default();
    let mut out = Vec::new();
    for v in lines {
        let cursor = v["__CURSOR"].as_str().map(str::to_string);
        if let Some(c) = &cursor
            && !seen.insert(c.clone())
        {
            continue;
        }
        let from_unit = engine && v["_SYSTEMD_UNIT"].as_str() == Some(unit) && v["_PID"].as_str() != Some("1");
        let from_systemd = v["_PID"].as_str() == Some("1") && v["UNIT"].as_str() == Some(unit);
        if !from_unit && !from_systemd {
            continue;
        }
        let msg = message(&v);
        let Some((kind, reason, exit_code, signal)) = classify(&msg, from_systemd) else {
            continue;
        };
        let boot = v["_BOOT_ID"].as_str().map(str::to_string);
        let mono = field_u64(&v, "__MONOTONIC_TIMESTAMP");
        let b = boot.clone().unwrap_or_default();
        if kind == "restart_scheduled" {
            let n = field_u64(&v, "N_RESTARTS")
                .map(|n| n as u32)
                .or_else(|| reason.as_deref().and_then(|s| s.parse().ok()));
            if let Some(n) = n {
                restarts.insert(b.clone(), n);
            }
        }
        // USER_HZ is 100 on every Linux Engine OS runs; start ticks are 10 ms.
        let process = mono.and_then(|m| {
            processes
                .iter()
                .filter(|e| e.boot_id.replace('-', "") == b.replace('-', "") && e.start_ticks * 10_000 <= m)
                .max_by_key(|e| e.start_ticks)
        });
        let origin =
            inherited.is_some_and(|(id, resumed)| same_boot(id, &b) && mono.is_some_and(|m| m * 1000 <= resumed));
        out.push(QuitEvent {
            session: r.id.clone(),
            boot_id: boot,
            app_pid: process.map(|e| e.pid),
            app_start_ticks: process.map(|e| e.start_ticks),
            engine_pid: process.filter(|_| engine).map(|e| e.pid),
            engine_start_ticks: process.filter(|_| engine).map(|e| e.start_ticks),
            at: field_u64(&v, "__REALTIME_TIMESTAMP").map(realtime),
            clock: "guest_realtime",
            monotonic_us: mono,
            source: if from_systemd { "systemd" } else { "launcher" },
            kind,
            reason,
            exit_code: exit_code.or_else(|| {
                (from_systemd && kind == "main_exited")
                    .then(|| field_u64(&v, "EXIT_STATUS").map(|s| s as i32))
                    .flatten()
            }),
            signal,
            restart_count: restarts.get(&b).copied().or(Some(0)),
            message: msg,
            cursor,
            confirmation: None,
            origin,
        });
    }
    out
}

/// A change of the guest's wall clock this large between two journal entries is
/// a step. timesyncd steps by 0.40 to 0.50 s and more once it has an answer, not
/// always saying so, and journald's own jitter stayed under 61 ms in every
/// recorded guest.
const STEP_US: i64 = 250_000;

/// How much of the stream one poll reads. A guest streams its whole boot in a
/// few of these.
const TAIL_BYTES: u64 = 4 << 20;

/// Follows the journal stream in a session's directory for steps of the guest's
/// clock, whoever writes it: QEMU from the diagnostics port or the supervisor
/// over SSH. The file may be emptied and begun again, and the journal may start
/// over in it, so an entry counts once by its place on the boot's own clock.
pub struct ClockTail {
    path: PathBuf,
    /// The file read so far, by inode, and how far.
    inode: u64,
    offset: u64,
    /// A line whose end was not there yet.
    partial: Vec<u8>,
    /// For each boot its latest entry: monotonic time, and realtime less that.
    last: BTreeMap<String, (i64, i64)>,
}

impl ClockTail {
    pub fn new(path: impl Into<PathBuf>) -> ClockTail {
        ClockTail {
            path: path.into(),
            inode: 0,
            offset: 0,
            partial: Vec::new(),
            last: BTreeMap::new(),
        }
    }

    /// The steps in what was written since the last poll.
    pub fn poll(&mut self) -> Vec<ClockStep> {
        let new = self.read().unwrap_or_default();
        let mut steps = Vec::new();
        let mut rest = std::mem::take(&mut self.partial);
        rest.extend_from_slice(&new);
        let whole = rest.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in rest[..whole].split(|b| *b == b'\n') {
            // Also the end of a line whose beginning an emptied file lost.
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                steps.extend(self.entry(&v));
            }
        }
        self.partial = rest.split_off(whole);
        steps
    }

    fn read(&mut self) -> std::io::Result<Vec<u8>> {
        let mut f = File::open(&self.path)?;
        let m = f.metadata()?;
        if m.ino() != self.inode || m.len() < self.offset {
            self.inode = m.ino();
            self.offset = 0;
            self.partial.clear();
        }
        f.seek(SeekFrom::Start(self.offset))?;
        let mut new = Vec::new();
        self.offset += f.take(TAIL_BYTES).read_to_end(&mut new)? as u64;
        Ok(new)
    }

    fn entry(&mut self, v: &Value) -> Option<ClockStep> {
        let mono = field_u64(v, "__MONOTONIC_TIMESTAMP")? as i64;
        let ahead = field_u64(v, "__REALTIME_TIMESTAMP")? as i64 - mono;
        let boot = v["_BOOT_ID"].as_str()?;
        let Some(last) = self.last.get_mut(boot) else {
            self.last.insert(boot.to_string(), (mono, ahead));
            return None;
        };
        if mono <= last.0 {
            return None;
        }
        let by = ahead - last.1;
        *last = (mono, ahead);
        (by.abs() > STEP_US).then(|| ClockStep {
            at: session::now(),
            by_ms: by / 1000,
            uptime_ms: Some(mono as u64 / 1000),
            source: "journal".into(),
        })
    }
}

/// JSON lines from a file, until the deadline.
fn json_lines(path: &Path, deadline: Instant) -> Box<dyn Iterator<Item = Value>> {
    match File::open(path) {
        Ok(f) => Box::new(
            BufReader::new(f)
                .split(b'\n')
                .map_while(|l| l.ok())
                .take_while(move |_| Instant::now() < deadline)
                .filter_map(|l| serde_json::from_slice(&l).ok()),
        ),
        Err(_) => Box::new(std::iter::empty()),
    }
}

/// Write `dst` through a temporary file in the same directory that only this
/// call can have created, then rename it over `dst`. A symlink already at
/// either name is replaced, never followed.
pub fn replace_file(dst: &Path, fill: impl FnOnce(&mut File) -> std::io::Result<()>) -> std::io::Result<u64> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = dst
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.partial", session::new_id().unwrap_or_default()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)?;
    let done = fill(&mut f).and_then(|_| f.flush()).and_then(|_| fs::rename(&tmp, dst));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done?;
    Ok(fs::metadata(dst).map(|m| m.len()).unwrap_or(0))
}

/// The journal as text, from its JSON.
fn render(src: &Path, dst: &Path, deadline: Instant) -> std::io::Result<u64> {
    replace_file(dst, |f| {
        let mut out = std::io::BufWriter::new(f);
        render_into(src, &mut out, deadline)?;
        out.flush()
    })
}

fn render_into(src: &Path, out: &mut impl Write, deadline: Instant) -> std::io::Result<()> {
    for v in json_lines(src, deadline) {
        writeln!(
            out,
            "{} {}[{}]: {}",
            field_u64(&v, "__REALTIME_TIMESTAMP").map(realtime).unwrap_or_default(),
            v["SYSLOG_IDENTIFIER"].as_str().unwrap_or("-"),
            v["_PID"].as_str().unwrap_or("-"),
            message(&v)
        )?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct Item {
    name: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn copy_item(src: &Path, out: &Path, name: &str, deadline: Instant) -> Item {
    if Instant::now() >= deadline {
        return Item {
            name: name.into(),
            status: "skipped",
            bytes: None,
            reason: Some("collect_timeout".into()),
        };
    }
    match fs::metadata(src) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Item {
            name: name.into(),
            status: "missing",
            bytes: None,
            reason: None,
        },
        Err(e) => Item {
            name: name.into(),
            status: "unreadable",
            bytes: None,
            reason: Some(e.to_string()),
        },
        Ok(_) => match File::open(src)
            .and_then(|mut from| replace_file(&out.join(name), |to| copy_until(&mut from, to, deadline)))
        {
            Ok(n) => Item {
                name: name.into(),
                status: "copied",
                bytes: Some(n),
                reason: None,
            },
            Err(e) => Item {
                name: name.into(),
                status: "unreadable",
                bytes: None,
                reason: Some(e.to_string()),
            },
        },
    }
}

/// Copy a restore's attempts, each a directory of what was kept of it, and list
/// every file.
fn copy_attempts(r: &Record, out: &Path, deadline: Instant) -> Vec<Item> {
    let mut items = Vec::new();
    let mut dirs = vec![PathBuf::from("attempts")];
    while let Some(rel) = dirs.pop() {
        let Ok(found) = fs::read_dir(r.paths.dir.join(&rel)) else {
            continue;
        };
        let to = out.join(&rel);
        // A link left at this name is replaced, not followed, as for a file.
        if to.is_symlink() {
            let _ = fs::remove_file(&to);
        }
        if let Err(e) = fs::create_dir_all(&to) {
            items.push(Item {
                name: rel.display().to_string(),
                status: "unwritable",
                bytes: None,
                reason: Some(e.to_string()),
            });
            continue;
        }
        for e in found.flatten() {
            let name = rel.join(e.file_name());
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(name),
                Ok(t) if t.is_file() => {
                    items.push(copy_item(&e.path(), out, &name.display().to_string(), deadline));
                }
                _ => {}
            }
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

/// The current quit-reason file and whether the launcher logs reasons at all.
/// Read with hexdump, as BusyBox on 5.3.0 has it while its od and head take
/// neither -A, -t nor -c; od is the fallback for a guest with GNU tools.
/// QEngine's Legacy unit runs Engine through start_legacy_engine.sh rather
/// than the vendor launcher, so Legacy firmware logs no reasons even where the
/// vendor script is on disk; systemd's lines about the unit still count.
fn quit_file_script(unit: &str) -> String {
    format!("u={}\n", guest::shell_quote(unit))
        + r#"echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
f=/tmp/engine-quit-reason
if [ -e "$f" ] || [ -L "$f" ]; then
  if [ -r "$f" ]; then echo quit_file=present; echo "quit_hex=$({ hexdump -v -n 4096 -e '/1 "%02x"' "$f" 2>/dev/null || od -An -tx1 -N 4096 "$f" | tr -d ' \n'; })"
  else echo quit_file=unreadable; fi
else echo quit_file=missing; fi
l=/usr/Engine/Scripts/engine
x=$(systemctl show "$u" -p ExecStart)
case "$x" in
  *start_legacy_engine*) echo launcher=qengine_legacy_wrapper ;;
  *runengine*)
    if [ -r "$l" ]; then
      case "$(cat "$l")" in *"Engine quit with reason"*) echo launcher=logs_quit_reasons ;; *) echo launcher=unrecognized ;; esac
    else echo launcher=missing; fi ;;
  *) echo launcher=unrecognized ;;
esac
true"#
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

/// Copy until the end or the deadline.
fn copy_until(from: &mut File, to: &mut File, deadline: Instant) -> std::io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    while Instant::now() < deadline {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n])?;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "collect timed out mid-copy",
    ))
}

/// Run a guest command with its stdout going to a file. How much came, and why it
/// was not all of it: a command that ran out of time leaves what it had said.
fn guest_to_file(r: &Record, t: &SshTarget, cmd: &str, dst: &Path, deadline: Instant) -> Result<(u64, Option<Error>)> {
    let mut result = None;
    replace_file(dst, |f| {
        let got = f
            .try_clone()
            .map_err(|e| Error::internal("io_error", e.to_string()))
            .and_then(|c| guest::run_into(r, t, cmd, deadline, c));
        let had = f.metadata().map_or(0, |m| m.len());
        let got = match got {
            Ok(n) => Ok((n, None)),
            Err(e) if e.code == "guest_command_timeout" && had > 0 => Ok((had, Some(e))),
            Err(e) => Err(e),
        };
        let ok = got.is_ok();
        result = Some(got);
        if ok {
            Ok(())
        } else {
            Err(std::io::Error::other("guest command failed"))
        }
    })
    .ok();
    result.unwrap_or_else(|| Err(Error::io("writing", dst, std::io::Error::other("could not create"))))
}

pub struct CollectRequest<'a> {
    pub out: &'a Path,
    pub timeout: Duration,
    /// None for whichever unit runs the application in this guest.
    pub unit: Option<&'a str>,
}

pub fn collect(repo: &Repo, id: &str, req: CollectRequest) -> Result<Value> {
    let started = Instant::now();
    // The guest gets all but the last second; the rest, parsing and writing,
    // stops at the end of the timeout and writes what it has.
    let end = started + req.timeout;
    let deadline = end - Duration::from_secs(1).min(req.timeout / 2);
    let r = session::find(repo, id)?;
    if session::effective_state(&r) == session::SessionState::Running {
        guest::not_busy(&r)?;
    }
    let app = GuestApp::of(repo, &r)?;
    let out = req.out;
    fs::create_dir_all(out).map_err(|e| Error::io("creating", out, e))?;
    let out = &out.canonicalize().map_err(|e| Error::io("resolving", out, e))?;
    // Never into session storage, where a session.json written here could
    // replace a live session's record.
    for storage in [session::state_root(repo), session::runtime_root()] {
        let storage = storage.canonicalize().unwrap_or(storage);
        if out.starts_with(&storage) {
            return Err(Error::invalid(
                "out_in_session_storage",
                format!(
                    "{} is inside {}; collect somewhere else",
                    out.display(),
                    storage.display()
                ),
            ));
        }
    }
    let mut items = Vec::new();
    let mut missing: Vec<Value> = Vec::new();

    for (src, name) in [
        (r.paths.record.clone(), "session.json"),
        (r.paths.dir.join("serial.log"), "serial.log"),
        (r.paths.launcher_log.clone(), "launcher.log"),
        (r.paths.supervisor_log.clone(), "supervisor.log"),
        (r.paths.events_log.clone(), "qmp-events.jsonl"),
        (r.paths.journal_stream.clone(), "journal-stream.jsonl"),
    ] {
        // While QEMU runs from a checkout path QEMU cannot take, the serial
        // log is in the runtime directory until the session ends.
        let src = if name == "serial.log" && !src.exists() && r.paths.serial_log.exists() {
            r.paths.serial_log.clone()
        } else if name == "journal-stream.jsonl" && r.paths.diag_log.exists() {
            r.paths.diag_log.clone()
        } else {
            src
        };
        items.push(copy_item(&src, out, name, end));
    }
    items.extend(copy_attempts(&r, out, end));
    let stream_copied = items
        .iter()
        .any(|i| i.name == "journal-stream.jsonl" && i.status == "copied");

    // The live guest, when there is one to ask.
    let eff = session::effective_state(&r);
    let target = SshTarget::from_record(&r);
    // Which unit runs the application: asked of a running guest, otherwise, or
    // when it does not answer, read from the journal it streamed, where jp07.service shows on early SC5000.
    // None for a family with nothing recorded and no unit given.
    let unit: Option<String> = match (req.unit, &app.application) {
        (Some(u), _) => Some(u.to_string()),
        (None, None) => None,
        (None, Some(a)) => match (&eff, &target) {
            (session::SessionState::Running, Ok(t)) => guest::app_unit(&r, t, a, deadline),
            _ => None,
        }
        .or_else(|| {
            let streamed = out.join("journal-stream.jsonl");
            a.units
                .iter()
                .filter(|_| stream_copied)
                .find(|u| {
                    json_lines(&streamed, end)
                        .any(|v| v["_SYSTEMD_UNIT"].as_str() == Some(u) || v["UNIT"].as_str() == Some(u))
                })
                .cloned()
        })
        .or_else(|| a.units.first().cloned()),
    };
    let unit = unit.as_deref();
    // The build this session ran, as it recorded it at start; the instance
    // may have been rebuilt since, which is reported beside it.
    let manifest_read = identity::session_manifest(&r);
    let instance_now = identity::read_instance_manifest(&r.instance_dir);
    let manifest = identity::manifest_of(&manifest_read);
    let mut journal_live = false;
    // journalctl prints the oldest first, so then its newest entries are missing.
    let mut journal_cut = false;
    let mut live_app: Option<GuestProc> = None;
    let mut live_boot: Option<String> = None;
    let mut current_boot: Option<String> = None;
    let mut guest_identity: Value =
        json!({ "status": "not_asked", "reason": "the session is not running with guest access" });
    let mut quit_file = json!({ "state": "not_checked" });
    let mut launcher = Value::Null;
    let mut boot_now = None;
    match (&eff, &target) {
        (session::SessionState::Running, Ok(t)) => {
            let dst = out.join("journal.jsonl");
            // Two thirds of the time at most, and the short questions after it
            // the rest: under TCG a journal of a few minutes can take all of it.
            // They cannot go first, since quit history holds an exit it reads
            // against the application that was still there afterwards.
            let now = Instant::now();
            let share = now + deadline.saturating_duration_since(now) * 2 / 3;
            match guest_to_file(&r, t, "journalctl -b 0 -o json --no-pager", &dst, share) {
                Ok((n, cut)) => {
                    journal_live = true;
                    journal_cut = cut.is_some();
                    items.push(Item {
                        name: "journal.jsonl".into(),
                        status: if journal_cut { "truncated" } else { "copied" },
                        bytes: Some(n),
                        reason: cut.map(|e| e.message),
                    });
                }
                Err(e) => {
                    missing.push(json!({ "name": "journal.jsonl", "reason": e.code, "message": e.message }));
                }
            }
            match unit
                .filter(|_| app.is_engine())
                .map(|u| guest::run(&r, t, &quit_file_script(u), deadline, 1 << 16))
            {
                // The file is Engine's and its launcher reads it.
                None => quit_file = json!({ "state": "unsupported" }),
                Some(Ok(o)) if o.exit_code == 0 => {
                    let get = |k: &str| {
                        o.stdout
                            .lines()
                            .find_map(|l| l.strip_prefix(&format!("{k}=")).map(str::to_string))
                    };
                    boot_now = get("boot_id");
                    let state = get("quit_file").unwrap_or_else(|| "unknown".into());
                    let content = get("quit_hex").map(|h| String::from_utf8_lossy(&unhex(&h)).into_owned());
                    quit_file = json!({
                        "state": state, "content": content, "provisional": true,
                        "boot_id": boot_now, "observed_at": session::now(),
                    });
                    launcher = json!(get("launcher"));
                }
                Some(Ok(o)) => quit_file = json!({ "state": "unknown", "error": o.stderr }),
                Some(Err(e)) => quit_file = json!({ "state": "unknown", "error": e.code }),
            }
            // The live application, which quit history and registrations are
            // checked against, and the guest's side of identity.
            // Only a probe that read every one of the unit's processes says
            // which is there and which is not.
            let look = unit.and_then(|u| guest::unit_probe(&r, t, u, &app, deadline).ok());
            if let Some(p) = &look {
                current_boot = Some(p.boot_id.clone());
                if p.procs_complete {
                    live_app = app.application.as_ref().and_then(|a| p.app(a)).cloned();
                    live_boot = Some(p.boot_id.clone());
                }
            }
            guest_identity = match identity::probe(&r, t, live_app.as_ref().map(|e| e.pid), deadline) {
                Ok(g) => {
                    // The guest rebooted between the two probes: the new boot
                    // is known, its processes are not. The same boot with the
                    // process not confirmed again: what is there now is unknown.
                    if let Some(b) = g.boot_id.as_deref()
                        && current_boot.as_deref().is_none_or(|c| !same_boot(c, b))
                    {
                        current_boot = Some(b.to_string());
                        live_boot = None;
                        live_app = None;
                    } else if let Some(e) = &live_app
                        && !live_boot.as_deref().is_some_and(|b| g.engine_still(e, b))
                    {
                        live_boot = None;
                        live_app = None;
                    }
                    let probe = identity::probe_report(
                        &app,
                        manifest,
                        &g,
                        live_app.as_ref(),
                        None,
                        identity::DEFAULT_STALE_AFTER,
                        identity::Resumed::of(&r).as_ref(),
                    )
                    .seen_by(look.as_ref(), &app);
                    let mut check = identity::manifest_check(
                        &manifest_read,
                        &g.manifest,
                        r.identity["instance_build"]["build_id"].as_str(),
                    );
                    identity::check_library(&mut check, manifest, &g);
                    let mods = if app.is_engine() {
                        identity::registrations(
                            manifest,
                            g.montero_log.as_deref(),
                            live_app.as_ref(),
                            g.maps_montero,
                            g.collector_installed,
                        )
                    } else {
                        identity::not_engine(&app.family)
                    };
                    let seen = live_app
                        .as_ref()
                        .map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks }));
                    json!({
                        "status": "asked",
                        "boot_id": g.boot_id,
                        "app": seen,
                        "engine": seen.as_ref().filter(|_| app.is_engine()),
                        "manifest": check,
                        "mods": mods,
                        "collector": {
                            "installed": g.collector_installed,
                            "unit": g.collector_unit,
                            "snapshot": g.snapshot,
                            "status": probe.collector.0,
                            "detail": probe.collector.1,
                        },
                        "ui_responsiveness": { "status": probe.ui_responsiveness.0, "detail": probe.ui_responsiveness.1 },
                        "initialization": { "status": probe.initialization.0, "detail": probe.initialization.1 },
                    })
                }
                Err(e) => json!({ "status": "failed", "error": e.code, "message": e.message }),
            };
        }
        (session::SessionState::Running, Err(e)) => {
            missing.push(json!({ "name": "journal.jsonl", "reason": e.code, "message": e.message }));
        }
        (s, _) => {
            missing.push(json!({ "name": "journal.jsonl", "reason": "session_not_running", "message": format!("the session is {s:?}; the guest cannot be asked") }));
        }
    }
    if let Some(b) = &boot_now
        && !r.boots.iter().any(|x| &x.boot_id == b)
    {
        let b = b.clone();
        let _ = session::update(&r.paths, |r| r.saw_boot(&b));
    }

    // Quit history from the live journal and the stream, each entry once, and
    // only from files this run wrote: a directory used before may hold
    // another session's.
    let r = session::find(repo, id).unwrap_or(r);
    let none = || -> Box<dyn Iterator<Item = Value>> { Box::new(std::iter::empty()) };
    let live = if journal_live {
        json_lines(&out.join("journal.jsonl"), end)
    } else {
        none()
    };
    let streamed = if stream_copied {
        json_lines(&out.join("journal-stream.jsonl"), end)
    } else {
        none()
    };
    let mut lines = live.chain(streamed);
    let mut events = quit_events(&r, unit.unwrap_or_default(), app.is_engine(), &mut lines);
    events.sort_by_key(|e| (e.at.clone(), e.monotonic_us));
    let stream_has = stream_copied;
    let release = manifest.and_then(|m| m["firmware"]["release"].as_str());
    let launcher_logs = launcher.as_str() == Some("logs_quit_reasons");
    confirm(
        &mut events,
        &r,
        live_app.as_ref(),
        live_boot.as_deref(),
        current_boot.as_deref(),
        launcher_logs && release.is_some_and(|rel| REVIEWED_LAUNCHERS.contains(&rel)),
    );
    let journal = if journal_cut {
        "live_truncated"
    } else if journal_live {
        "live"
    } else if stream_has {
        "stream_only"
    } else {
        "none"
    };
    let coverage = json!({
        "journal": journal,
        "stream": stream_has,
        "launcher": launcher,
        "boots": r.boots,
        "unsupported": !app.is_engine() || launcher.as_str().is_some_and(|l| l != "logs_quit_reasons"),
        "firmware": {
            "release": release,
            "launcher_reviewed": release.is_some_and(|rel| REVIEWED_LAUNCHERS.contains(&rel)),
        },
        "gaps": coverage_gaps(&r, app.is_engine(), &events, journal, stream_has, launcher.as_str(), release),
    });
    let qmp: Vec<Value> = json_lines(&r.paths.events_log, end)
        .filter(|e| {
            matches!(
                e["event"].as_str(),
                Some("SHUTDOWN" | "RESET" | "POWERDOWN" | "GUEST_PANICKED")
            )
        })
        .collect();
    let live_seen = live_app
        .as_ref()
        .map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks, "boot_id": live_boot }));
    let mut quit = json!({
        "session": r.id,
        "family": app.family,
        "application": app.application.as_ref().map(|a| a.name()),
        "build": match manifest {
            Some(m) => identity::summary(m),
            None => json!({ "status": manifest_read["status"] }),
        },
        "runtime": {
            "qengine": r.identity["runtime"],
            "launch_profile": r.identity["launch_profile"],
            "collector": guest_identity["collector"]["status"],
        },
        "live_app": live_seen,
        "live_engine": live_seen.as_ref().filter(|_| app.is_engine()),
        "unit": unit,
        "coverage": coverage,
        "events": events,
        "quit_file": quit_file,
        "qmp_events": qmp,
        "guest_shutdown": r.guest_shutdown,
        "resets": r.resets,
        "qemu_exit": r.exit,
        "failure": r.failure,
    });
    // The boot it was resumed in, and where in it this session's history starts.
    if let Some(v) = &r.restore {
        quit["restored_from"] = json!({
            "snapshot": v.snapshot,
            "session": v.origin_session,
            "boot_id": guest::inherited_boot(&r),
            "resume_uptime_ns": guest::resumed_at_uptime(&r),
        });
    }
    let qpath = out.join("quit-reasons.json");
    let n = replace_file(&qpath, |f| {
        f.write_all(&serde_json::to_vec_pretty(&quit).expect("serializes"))
    })
    .map_err(|e| Error::io("writing", &qpath, e))?;
    items.push(Item {
        name: "quit-reasons.json".into(),
        status: "written",
        bytes: Some(n),
        reason: None,
    });
    // The build and the run, side by side.
    let mut ident = json!({
        "session": r.id,
        "instance": r.instance,
        "build": manifest_read,
        "instance_now": {
            "status": instance_now["status"],
            "build_id": instance_now["build_id"],
            // Unknown when the session recorded no build to compare with.
            "rebuilt_since": if manifest_read["build_id"].is_null() {
                Value::Null
            } else {
                json!(instance_now["build_id"] != manifest_read["build_id"])
            },
        },
        "runtime": {
            "this_qengine": identity::runtime_build(),
            "at_start": r.identity,
            "session_env": { "MONTERO_SESSION": r.session_env.get("MONTERO_SESSION") },
            "launch": r.launch,
            "options": r.options,
        },
        "guest": guest_identity,
    });
    if r.restore.is_some() {
        ident["runtime"]["channel"] = json!(r.channel());
    }
    let ipath = out.join("identity.json");
    let n = replace_file(&ipath, |f| {
        f.write_all(&serde_json::to_vec_pretty(&ident).expect("serializes"))
    })
    .map_err(|e| Error::io("writing", &ipath, e))?;
    items.push(Item {
        name: "identity.json".into(),
        status: "written",
        bytes: Some(n),
        reason: None,
    });
    let text_src = if journal_live && !(journal_cut && stream_has) {
        Some(out.join("journal.jsonl"))
    } else if stream_has {
        Some(out.join("journal-stream.jsonl"))
    } else {
        None
    };
    if let Some(src) = text_src {
        if let Ok(n) = render(&src, &out.join("journal.txt"), end) {
            // It stops where the time runs out: 45 MB of a Prime 4 1.3.3's journal
            // take longer than a short --timeout leaves.
            let late = Instant::now() >= end;
            items.push(Item {
                name: "journal.txt".into(),
                status: if late { "truncated" } else { "written" },
                bytes: Some(n),
                reason: late.then(|| "collect_timeout".into()),
            });
        }
    }
    let manifest = json!({
        "session": r.id,
        "instance": r.instance,
        "state": eff,
        "out": out,
        "items": items,
        "missing": missing,
        "quit_events": events.iter().filter(|e| !e.origin).count(),
        "build_id": manifest.and_then(|m| m["build_id"].as_str()),
        "guest_manifest": ident["guest"]["manifest"]["status"],
        "elapsed_ms": started.elapsed().as_millis(),
        "timed_out": Instant::now() >= end,
        "summary": r.summary,
    });
    let mpath: PathBuf = out.join("collect.json");
    replace_file(&mpath, |f| {
        f.write_all(&serde_json::to_vec_pretty(&manifest).expect("serializes"))
    })
    .map_err(|e| Error::io("writing", &mpath, e))?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(engines: &[(&str, i32, u64)], boots: &[&str]) -> Record {
        let paths = session::Paths::new(Path::new("/s"), Path::new("/r"), "abcdefghij");
        serde_json::from_value(json!({
            "record_version": 1, "id": "abcdefghij", "instance": "i", "instance_dir": "/i",
            "repo_root": "/", "state": "running", "created_at": "t", "updated_at": "t", "host": {},
            "options": { "display": null, "gl": null, "ephemeral": true, "audio_backend": null,
                         "forwards": [], "require_accel": null, "start_timeout": 1 },
            "session_env": {}, "summary": {}, "endpoints": {}, "paths": paths, "launch": {},
            "supervisor": null, "qemu": null, "accel_actual": null, "qemu_version": null,
            "stop_requested_at": null, "exit": null, "failure": null, "events": [],
            "boots": boots.iter().map(|b| json!({ "boot_id": b, "first_seen": "t" })).collect::<Vec<_>>(),
            "engines": engines.iter().map(|(b, p, st)| json!({
                "boot_id": b, "pid": p, "start_ticks": st, "exe": "/usr/Engine/Engine", "first_seen": "t",
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn line(boot: &str, mono_s: u64, msg: &str) -> Value {
        json!({
            "__CURSOR": format!("c{mono_s}{msg}"), "_BOOT_ID": boot, "_PID": "400",
            "_SYSTEMD_UNIT": "engine.service", "__MONOTONIC_TIMESTAMP": (mono_s * 1_000_000).to_string(),
            "MESSAGE": msg,
        })
    }

    /// What quit_lines_script leaves of a journal, run here by this machine's
    /// own shell and sed.
    fn quit_lines(engine: bool, journalctl: &str, cap: usize) -> guest::GuestOutput {
        let script = quit_lines_script("engine.service", engine);
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("journalctl() {{ {journalctl}\n}}\n{script}")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stderr), "");
        guest::GuestOutput {
            exit_code: out.status.code().unwrap(),
            signal: None,
            stdout: String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(cap)]).into_owned(),
            stderr: String::new(),
            stdout_base64: None,
            truncated: out.stdout.len() > cap,
            elapsed_ms: 0,
        }
    }

    #[test]
    fn the_guest_sends_only_what_quit_history_reads() {
        let systemd = |t: u64, msg: &str| {
            let mut v = line("b1", t, msg);
            let o = v.as_object_mut().unwrap();
            o.remove("_SYSTEMD_UNIT");
            o.insert("UNIT".into(), json!("engine.service"));
            o.insert("_PID".into(), json!("1"));
            v
        };
        let mut all = Vec::new();
        for (i, m) in [
            "Engine quit with reason: Reboot",
            "WARNING: Unknown quit reason \"x\"",
            "Crash with: SIGSEGV",
            "\t Crash with: SIGABRT",
            "Unknown exit code: (3)",
            "Engine exited cleanly without quit reason",
            "***** SOFT RESET *****",
            "Powering off.",
            "Rebooting.",
            "Rebooting into update mode.",
            "Starting test app.",
            "Starting controller mode.",
            "Switching mux",
        ]
        .iter()
        .enumerate()
        {
            all.push(line("b1", i as u64, m));
            all.push(line("b1", 100 + i as u64, "[D] Engine at work, Crash with: nothing"));
        }
        let mut bytes = line("b1", 300, "");
        bytes["MESSAGE"] = json!("Crash with: \u{1b}[1mSIGBUS".bytes().collect::<Vec<u8>>());
        all.push(bytes);
        all.push(systemd(
            301,
            "engine.service: Main process exited, code=killed, status=11/SEGV",
        ));
        all.push(systemd(
            302,
            "engine.service: Scheduled restart job, restart counter is at 1.",
        ));
        all.push(systemd(303, "Started Engine."));

        let r = record(&[], &["b1"]);
        let events = |engine: bool, lines: Vec<Value>| {
            serde_json::to_value(quit_events(&r, "engine.service", engine, &mut lines.into_iter())).unwrap()
        };
        let dir = std::env::temp_dir().join(format!("qe-quitlines-{}", session::new_id().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("journal");
        for spaced in [false, true] {
            let text: String = all
                .iter()
                .map(|v| {
                    let l = v.to_string();
                    // systemd before 236 or so writes "KEY" : "value".
                    if spaced { l.replace("\":", "\" : ") } else { l }
                })
                .map(|l| l + "\n")
                .collect();
            fs::write(&file, text).unwrap();
            for engine in [true, false] {
                let o = quit_lines(engine, &format!("cat {}", file.display()), 1 << 20);
                assert!(quit_lines_whole(&o), "{o:?}");
                let kept: Vec<Value> = o.stdout.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
                assert_eq!(kept.len(), if engine { 17 } else { 3 });
                assert_eq!(events(engine, kept), events(engine, all.clone()), "{engine} {spaced}");
            }
            let o = quit_lines(true, &format!("cat {}", file.display()), 500);
            assert!(!quit_lines_whole(&o), "a cut journal passed for a whole one");
        }
        fs::remove_dir_all(&dir).unwrap();
        assert!(!quit_lines_whole(&quit_lines(true, "return 1", 1 << 20)));
        assert!(quit_lines_whole(&quit_lines(true, ":", 1 << 20)));
    }

    fn confirmed(r: &Record, live: Option<(i32, u64)>, live_boot: Option<&str>, reviewed: bool) -> Vec<&'static str> {
        let lines = vec![line("b1", 20, "Engine quit with reason: Reboot")];
        let mut ev = quit_events(r, "engine.service", true, &mut lines.into_iter());
        let live = live.map(|(pid, start_ticks)| GuestProc {
            pid,
            start_ticks,
            exe: "/usr/Engine/Engine".into(),
        });
        confirm(&mut ev, r, live.as_ref(), live_boot, None, reviewed);
        ev.iter().filter_map(|e| e.confirmation).collect()
    }

    #[test]
    fn exits_confirmed_by_evidence() {
        // Engine 420 started at 9 s, the reason logged at 20 s.
        let one = record(&[("b1", 420, 900)], &["b1"]);
        // A later Engine in the same boot.
        let two = record(&[("b1", 420, 900), ("b1", 500, 2500)], &["b1"]);
        assert_eq!(confirmed(&two, None, None, false), ["child_exit_seen"]);
        // That Engine is still the live one.
        assert_eq!(confirmed(&one, Some((420, 900)), Some("b1"), true), ["contradicted"]);
        // Asked in the same boot, and another process runs, or none.
        assert_eq!(
            confirmed(&one, Some((600, 3000)), Some("b1"), false),
            ["child_exit_seen"]
        );
        assert_eq!(confirmed(&one, None, Some("b1"), false), ["child_exit_seen"]);
        // A reboot seen only as the current boot, with nothing of its
        // processes read, still ends the earlier boot.
        let lines = vec![line("b1", 20, "Engine quit with reason: Reboot")];
        let mut ev = quit_events(&one, "engine.service", true, &mut lines.into_iter());
        confirm(&mut ev, &one, None, None, Some("b2"), false);
        assert_eq!(ev[0].confirmation, Some("child_exit_seen"));
        // The boot ended.
        let rebooted = record(&[("b1", 420, 900)], &["b1", "b2"]);
        assert_eq!(confirmed(&rebooted, None, None, false), ["child_exit_seen"]);
        // A start of the unit that the wall clock puts after the exit but the
        // boot's clock puts before it confirms nothing.
        let lines = vec![
            {
                let mut l = line("b1", 5, "Started Engine.");
                l["_PID"] = json!("1");
                l["UNIT"] = json!("engine.service");
                l["__REALTIME_TIMESTAMP"] = json!("2000000000000000");
                l
            },
            {
                let mut l = line("b1", 20, "Engine quit with reason: Reboot");
                l["__REALTIME_TIMESTAMP"] = json!("1000000000000000");
                l
            },
        ];
        let mut ev = quit_events(&one, "engine.service", true, &mut lines.into_iter());
        ev.sort_by_key(|e| (e.at.clone(), e.monotonic_us));
        confirm(&mut ev, &one, None, None, None, false);
        assert_eq!(
            ev.iter().filter_map(|e| e.confirmation).collect::<Vec<_>>(),
            ["unconfirmed"]
        );
        // Nothing else to go on: only a reviewed launcher's line counts.
        assert_eq!(confirmed(&one, None, None, true), ["launcher_logged_after_exit"]);
        assert_eq!(confirmed(&one, None, None, false), ["unconfirmed"]);
        // No Engine was seen to give it to.
        assert_eq!(confirmed(&record(&[], &["b1"]), None, None, true), ["unattributed"]);
    }

    #[test]
    fn gaps_are_said() {
        let r = record(&[], &["b1", "b2"]);
        let lines = vec![line("b2", 20, "Engine quit with reason: Reboot")];
        let ev = quit_events(&r, "engine.service", true, &mut lines.into_iter());
        let gaps = coverage_gaps(&r, true, &ev, "none", false, Some("qengine_legacy_wrapper"), None);
        let text = gaps.join("\n");
        for want in [
            "no guest journal",
            "no journal stream",
            "boot b1",
            "logs no quit reasons",
            "release is unknown",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        assert!(!text.contains("boot b2") && !text.contains("limit"));
        let gaps = coverage_gaps(&r, true, &ev, "live", true, Some("logs_quit_reasons"), Some("5.1.0"));
        assert_eq!(gaps.len(), 2, "{gaps:?}");
        assert!(gaps[1].contains("5.1.0's launcher has not been reviewed"));
        assert!(
            coverage_gaps(
                &record(&[], &[]),
                true,
                &[],
                "live",
                true,
                Some("logs_quit_reasons"),
                Some("5.3.0")
            )
            .is_empty()
        );
        let mut r = record(&[], &[]);
        r.journal_cut = Some(session::JournalCut {
            at: "2026-01-02T03:04:05Z".into(),
            bytes: 7,
        });
        let gaps = coverage_gaps(&r, true, &[], "live", true, Some("logs_quit_reasons"), Some("5.3.0"));
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("ended at 2026-01-02T03:04:05Z"), "{gaps:?}");
    }

    /// Another family's exits come from systemd alone, tied to its own process.
    #[test]
    fn other_families_have_systemd_only() {
        let mut r = record(&[], &["b1"]);
        r.applications.push(session::AppSeen {
            boot_id: "b1".into(),
            pid: 534,
            start_ticks: 900,
            exe: "/usr/bin/MPC Sample".into(),
            first_seen: "t".into(),
            inherited: false,
        });
        let systemd = |s: u64, m: &str| {
            let mut l = line("b1", s, m);
            l["_PID"] = json!("1");
            l["UNIT"] = json!("ac50.service");
            l
        };
        let mut said = line("b1", 19, "Engine quit with reason: Reboot");
        said["_SYSTEMD_UNIT"] = json!("ac50.service");
        let lines = vec![
            said,
            systemd(20, "ac50.service: Main process exited, code=killed, status=9/KILL"),
            systemd(21, "ac50.service: Scheduled restart job, restart counter is at 1."),
        ];
        let ev = quit_events(&r, "ac50.service", false, &mut lines.into_iter());
        assert_eq!(
            ev.iter().map(|e| e.kind).collect::<Vec<_>>(),
            ["main_killed", "restart_scheduled"]
        );
        assert_eq!((ev[0].app_pid, ev[0].engine_pid), (Some(534), None));
        let gaps = coverage_gaps(&r, false, &ev, "live", true, None, Some("1.4.0"));
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("systemd alone"));
    }

    #[test]
    fn launcher_and_systemd_lines() {
        assert_eq!(
            classify("Engine quit with reason: Poweroff", false).map(|c| (c.0, c.1)),
            Some(("quit_reason", Some("Poweroff".to_string())))
        );
        assert_eq!(
            classify("Engine quit with reason: ", false).map(|c| c.1),
            Some(Some(String::new())),
            "an empty reason is kept"
        );
        assert_eq!(
            classify("Crash with: SEGV", false).map(|c| c.3),
            Some(Some("SEGV".into()))
        );
        assert_eq!(classify("Unknown exit code: (3)", false).map(|c| c.2), Some(Some(3)));
        assert_eq!(
            classify("engine.service: Main process exited, code=killed, status=11/SEGV", true).map(|c| (c.0, c.3)),
            Some(("main_killed", Some("SIGSEGV".into())))
        );
        assert_eq!(
            classify(
                "engine.service: Main process exited, code=exited, status=1/FAILURE",
                true
            )
            .map(|c| c.2),
            Some(Some(1))
        );
        assert_eq!(
            classify("engine.service: Scheduled restart job, restart counter is at 2.", true).map(|c| c.1),
            Some(Some("2".into()))
        );
        assert!(classify("Engine quit with reason: x", true).is_none());
        assert!(classify("ordinary Engine log", false).is_none());
    }

    #[test]
    fn quits_split_where_the_guest_resumed() {
        let mut r = record(&[("b1", 420, 900), ("b1", 500, 9_000), ("b2", 700, 900)], &["b1", "b2"]);
        // An old record has none of the restore's fields.
        assert!(r.restore.is_none() && r.restored().is_none() && !r.boots[0].inherited);
        let lines = || {
            let quit = |boot, at| line(boot, at, "Engine quit with reason: Reboot");
            vec![quit("b1", 80), quit("b1", 81), quit("b2", 20)].into_iter()
        };
        let origins = |r: &Record| -> Vec<bool> {
            let ev = quit_events(r, "engine.service", true, &mut lines());
            let v = serde_json::to_value(&ev).unwrap();
            assert!(
                v.as_array()
                    .unwrap()
                    .iter()
                    .zip(&ev)
                    .all(|(v, e)| v.get("origin").is_some() == e.origin)
            );
            ev.iter().map(|e| e.origin).collect()
        };
        assert_eq!(origins(&r), [false; 3]);
        r.restore = Some(crate::restore::Restore {
            baseline: Some(crate::restore::Baseline {
                boot_id: "b1".into(),
                uptime_ns: 70_000_000_000,
                ..Default::default()
            }),
            resume_uptime_ns: Some(80_000_000_000),
            ..Default::default()
        });
        // At it is still the origin's, and another boot's early quit never is.
        assert_eq!(origins(&r), [true, false, false]);
        // After a reset the first boot's history is still split there.
        r.resets = 1;
        assert_eq!(origins(&r), [true, false, false]);
    }

    /// A journal line of boot `b` at `mono_ms`, its clock `ahead_ms` ahead of a
    /// fixed time.
    fn entry(b: &str, mono_ms: i64, ahead_ms: i64) -> String {
        let real = 1_700_000_000_000 + mono_ms + ahead_ms;
        format!(
            "{{\"__REALTIME_TIMESTAMP\":\"{real}000\",\"__MONOTONIC_TIMESTAMP\":\"{mono_ms}000\",\"_BOOT_ID\":\"{b}\"}}\n"
        )
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qengine-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clock_steps_in_the_stream() {
        let dir = scratch("tail");
        let path = dir.join("journal-stream.jsonl");
        let mut tail = ClockTail::new(&path);
        assert!(tail.poll().is_empty(), "no file yet");
        let add = |text: &str| {
            let mut f = fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
            f.write_all(text.as_bytes()).unwrap();
        };
        let by = |steps: Vec<ClockStep>| steps.iter().map(|s| s.by_ms).collect::<Vec<_>>();

        // The end of a line whose beginning was cut, then journald's jitter.
        add("GE\":\"x\"}\n");
        add(&entry("b1", 1000, 0));
        add(&entry("b1", 2000, 60));
        add(&entry("b1", 3000, 0));
        assert!(tail.poll().is_empty());
        // timesyncd's step, its line arriving in two halves.
        let line = entry("b1", 4000, 480);
        add(&line[..50]);
        assert!(tail.poll().is_empty());
        add(&line[50..]);
        let steps = tail.poll();
        assert_eq!((steps[0].uptime_ms, steps[0].source.as_str()), (Some(4000), "journal"));
        assert_eq!(by(steps), [480]);
        assert!(tail.poll().is_empty());
        // Another boot has its own clock, and the first again after it.
        add(&entry("b2", 500, 90_000));
        add(&entry("b2", 600, 89_700));
        add(&entry("b1", 5000, 480));
        assert_eq!(by(tail.poll()), [-300]);
        // Emptied, with a line half read, and the same entries sent again.
        add("{\"half");
        assert!(tail.poll().is_empty());
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();
        add(&entry("b1", 3000, 0));
        add(&entry("b1", 4000, 480));
        add(&entry("b1", 6000, 980));
        assert_eq!(by(tail.poll()), [500]);
        // Another file in its place.
        fs::write(dir.join("new"), entry("b1", 7000, 0)).unwrap();
        fs::rename(dir.join("new"), &path).unwrap();
        assert_eq!(by(tail.poll()), [-980]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_long_stream_is_read_in_parts() {
        let dir = scratch("long-tail");
        let path = dir.join("s");
        let (mut text, mut n) = (String::new(), 0);
        while (text.len() as u64) < 2 * TAIL_BYTES + 1000 {
            n += 1;
            text += &entry("b1", n * 10, if n > 50_000 { 480 } else { 0 });
        }
        fs::write(&path, &text).unwrap();
        let mut tail = ClockTail::new(&path);
        let mut found = Vec::new();
        for polls in 1..=3 {
            found.extend(tail.poll());
            assert_eq!(tail.offset, (polls * TAIL_BYTES).min(text.len() as u64));
        }
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uptime_ms, Some(500_010));
        fs::remove_dir_all(&dir).unwrap();
    }
}
