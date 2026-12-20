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
//! identity.json holds the instance's manifest, the guest's copy checked
//! against it, the mods the live Engine registered and the probe's collector,
//! beside the runtime's identity.

use crate::error::{Error, Result};
use crate::guest::{self, GuestProc, SshTarget};
use crate::identity;
use crate::instance::Repo;
use crate::session::{self, Record};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One thing the launcher or systemd said about Engine ending or restarting.
#[derive(Debug, Clone, Serialize)]
pub struct QuitEvent {
    pub session: String,
    pub boot_id: Option<String>,
    /// The Engine process this most likely ended: the last one a probe saw start
    /// before it in the same boot. Null when no probe saw one.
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
    /// For an exit: what shows that the Engine process it names has gone.
    /// child_exit_seen, launcher_logged_after_exit, unconfirmed, contradicted
    /// (that process is still the live Engine) or unattributed (no process
    /// known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<&'static str>,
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

/// Mark each exit with what confirms it. `live` is the Engine a probe sees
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
            .engine_pid
            .zip(events[i].engine_start_ticks)
            .filter(|_| !boot.is_empty())
        else {
            events[i].confirmation = Some("unattributed");
            continue;
        };
        let still_live = live.is_some_and(|l| l.pid == pid && l.start_ticks == start)
            && live_boot.is_some_and(|b| same_boot(b, &boot));
        let later_engine = r
            .engines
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
        } else if later_engine || later_unit || boot_ended || gone_now {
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
        _ => {}
    }
    if !stream {
        gaps.push("no journal stream: exits in boots before the current one are not covered".into());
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

/// An Engine process a probe saw, by boot.
#[derive(Debug, Clone)]
pub struct EngineSeen {
    pub boot_id: String,
    pub pid: i32,
    pub start_ticks: u64,
}

fn engines_of(r: &Record) -> Vec<EngineSeen> {
    r.engines
        .iter()
        .map(|e| EngineSeen {
            boot_id: e.boot_id.clone(),
            pid: e.pid,
            start_ticks: e.start_ticks,
        })
        .collect()
}

/// Quit events from journal entries (JSON, one per line), in journal order,
/// each kept once by cursor. Only the unit's own output and systemd's lines
/// about it count.
pub fn quit_events(r: &Record, unit: &str, lines: &mut dyn Iterator<Item = Value>) -> Vec<QuitEvent> {
    let engines = engines_of(r);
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
        let from_unit = v["_SYSTEMD_UNIT"].as_str() == Some(unit) && v["_PID"].as_str() != Some("1");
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
        let engine = mono.and_then(|m| {
            engines
                .iter()
                .filter(|e| e.boot_id.replace('-', "") == b.replace('-', "") && e.start_ticks * 10_000 <= m)
                .max_by_key(|e| e.start_ticks)
        });
        out.push(QuitEvent {
            session: r.id.clone(),
            boot_id: boot,
            engine_pid: engine.map(|e| e.pid),
            engine_start_ticks: engine.map(|e| e.start_ticks),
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
        });
    }
    out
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
    use std::io::Read;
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

/// Run a guest command with its stdout going to a file.
fn guest_to_file(r: &Record, t: &SshTarget, cmd: &str, dst: &Path, deadline: Instant) -> Result<u64> {
    let mut result = None;
    replace_file(dst, |f| {
        let got = f
            .try_clone()
            .map_err(|e| Error::internal("io_error", e.to_string()))
            .and_then(|c| guest::run_into(r, t, cmd, deadline, c));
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
    /// None for whichever unit runs Engine in this guest.
    pub unit: Option<&'a str>,
}

pub fn collect(repo: &Repo, id: &str, req: CollectRequest) -> Result<Value> {
    let started = Instant::now();
    // The guest gets all but the last second; the rest, parsing and writing,
    // stops at the end of the timeout and writes what it has.
    let end = started + req.timeout;
    let deadline = end - Duration::from_secs(1).min(req.timeout / 2);
    let r = session::find(repo, id)?;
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
    let stream_copied = items
        .iter()
        .any(|i| i.name == "journal-stream.jsonl" && i.status == "copied");

    // The live guest, when there is one to ask.
    let eff = session::effective_state(&r);
    let target = SshTarget::from_record(&r);
    // Which unit runs Engine: asked of a running guest, otherwise read from
    // the journal it streamed, where jp07.service shows on early SC5000.
    let unit = match (req.unit, &eff, &target) {
        (Some(u), _, _) => u.to_string(),
        (None, session::SessionState::Running, Ok(t)) => {
            guest::engine_unit(&r, t, deadline).unwrap_or_else(|| guest::ENGINE_UNITS[0].to_string())
        }
        _ => guest::ENGINE_UNITS
            .iter()
            .find(|u| {
                json_lines(&r.paths.journal_stream, deadline)
                    .any(|v| v["_SYSTEMD_UNIT"].as_str() == Some(u) || v["UNIT"].as_str() == Some(u))
            })
            .unwrap_or(&guest::ENGINE_UNITS[0])
            .to_string(),
    };
    let unit = unit.as_str();
    // The build this session ran, as it recorded it at start; the instance
    // may have been rebuilt since, which is reported beside it.
    let manifest_read = identity::session_manifest(&r);
    let instance_now = identity::read_instance_manifest(&r.instance_dir);
    let manifest = identity::manifest_of(&manifest_read);
    let mut journal_live = false;
    let mut live_engine: Option<GuestProc> = None;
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
            match guest_to_file(&r, t, "journalctl -b 0 -o json --no-pager", &dst, deadline) {
                Ok(n) => {
                    journal_live = true;
                    items.push(Item {
                        name: "journal.jsonl".into(),
                        status: "copied",
                        bytes: Some(n),
                        reason: None,
                    });
                }
                Err(e) => {
                    missing.push(json!({ "name": "journal.jsonl", "reason": e.code, "message": e.message }));
                }
            }
            match guest::run(&r, t, &quit_file_script(unit), deadline, 1 << 16) {
                Ok(o) if o.exit_code == 0 => {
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
                Ok(o) => quit_file = json!({ "state": "unknown", "error": o.stderr }),
                Err(e) => quit_file = json!({ "state": "unknown", "error": e.code }),
            }
            // The live Engine, which quit history and registrations are
            // checked against, and the guest's side of identity.
            // Only a probe that read every one of the unit's processes says
            // which Engine is there and which is not.
            if let Ok(p) = guest::unit_probe(&r, t, unit, deadline) {
                current_boot = Some(p.boot_id.clone());
                if p.procs_complete {
                    live_engine = p.engine().cloned();
                    live_boot = Some(p.boot_id.clone());
                }
            }
            guest_identity = match identity::probe(&r, t, live_engine.as_ref().map(|e| e.pid), deadline) {
                Ok(g) => {
                    // The guest rebooted between the two probes: the new boot
                    // is known, its processes are not. The same boot with the
                    // Engine not confirmed again: what is there now is unknown.
                    if let Some(b) = g.boot_id.as_deref()
                        && current_boot.as_deref().is_none_or(|c| !same_boot(c, b))
                    {
                        current_boot = Some(b.to_string());
                        live_boot = None;
                        live_engine = None;
                    } else if let Some(e) = &live_engine
                        && !live_boot.as_deref().is_some_and(|b| g.engine_still(e, b))
                    {
                        live_boot = None;
                        live_engine = None;
                    }
                    let probe = identity::evaluate_probe(
                        manifest,
                        &g,
                        live_engine.as_ref(),
                        None,
                        identity::DEFAULT_STALE_AFTER,
                    );
                    json!({
                        "status": "asked",
                        "boot_id": g.boot_id,
                        "engine": live_engine.as_ref().map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks })),
                        "manifest": identity::manifest_check(&manifest_read, &g.manifest, r.identity["instance_build"]["build_id"].as_str()),
                        "mods": identity::registrations(manifest, g.montero_log.as_deref(), live_engine.as_ref(), g.maps_montero, g.collector_installed),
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
    let mut events = quit_events(&r, unit, &mut lines);
    events.sort_by_key(|e| (e.at.clone(), e.monotonic_us));
    let stream_has = stream_copied;
    let release = manifest.and_then(|m| m["firmware"]["release"].as_str());
    let launcher_logs = launcher.as_str() == Some("logs_quit_reasons");
    confirm(
        &mut events,
        &r,
        live_engine.as_ref(),
        live_boot.as_deref(),
        current_boot.as_deref(),
        launcher_logs && release.is_some_and(|rel| REVIEWED_LAUNCHERS.contains(&rel)),
    );
    let journal = if journal_live {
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
        "unsupported": launcher.as_str().is_some_and(|l| l != "logs_quit_reasons"),
        "firmware": {
            "release": release,
            "launcher_reviewed": release.is_some_and(|rel| REVIEWED_LAUNCHERS.contains(&rel)),
        },
        "gaps": coverage_gaps(&r, &events, journal, stream_has, launcher.as_str(), release),
    });
    let qmp: Vec<Value> = json_lines(&r.paths.events_log, end)
        .filter(|e| {
            matches!(
                e["event"].as_str(),
                Some("SHUTDOWN" | "RESET" | "POWERDOWN" | "GUEST_PANICKED")
            )
        })
        .collect();
    let quit = json!({
        "session": r.id,
        "build": match manifest {
            Some(m) => identity::summary(m),
            None => json!({ "status": manifest_read["status"] }),
        },
        "runtime": {
            "qengine": r.identity["runtime"],
            "launch_profile": r.identity["launch_profile"],
            "collector": guest_identity["collector"]["status"],
        },
        "live_engine": live_engine.as_ref().map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks, "boot_id": live_boot })),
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
    let ident = json!({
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
    let text_src = if journal_live {
        Some(out.join("journal.jsonl"))
    } else if stream_has {
        Some(out.join("journal-stream.jsonl"))
    } else {
        None
    };
    if let Some(src) = text_src {
        if let Ok(n) = render(&src, &out.join("journal.txt"), end) {
            items.push(Item {
                name: "journal.txt".into(),
                status: "written",
                bytes: Some(n),
                reason: None,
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
        "quit_events": quit["events"].as_array().map_or(0, |a| a.len()),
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
                "boot_id": b, "pid": p, "start_ticks": st, "exe": guest::ENGINE_EXE, "first_seen": "t",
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

    fn confirmed(r: &Record, live: Option<(i32, u64)>, live_boot: Option<&str>, reviewed: bool) -> Vec<&'static str> {
        let lines = vec![line("b1", 20, "Engine quit with reason: Reboot")];
        let mut ev = quit_events(r, "engine.service", &mut lines.into_iter());
        let live = live.map(|(pid, start_ticks)| GuestProc {
            pid,
            start_ticks,
            exe: guest::ENGINE_EXE.into(),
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
        let mut ev = quit_events(&one, "engine.service", &mut lines.into_iter());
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
        let mut ev = quit_events(&one, "engine.service", &mut lines.into_iter());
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
        let ev = quit_events(&r, "engine.service", &mut lines.into_iter());
        let gaps = coverage_gaps(&r, &ev, "none", false, Some("qengine_legacy_wrapper"), None);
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
        assert!(!text.contains("boot b2"));
        let gaps = coverage_gaps(&r, &ev, "live", true, Some("logs_quit_reasons"), Some("5.1.0"));
        assert_eq!(gaps.len(), 2, "{gaps:?}");
        assert!(gaps[1].contains("5.1.0's launcher has not been reviewed"));
        assert!(
            coverage_gaps(
                &record(&[], &[]),
                &[],
                "live",
                true,
                Some("logs_quit_reasons"),
                Some("5.3.0")
            )
            .is_empty()
        );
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
}
