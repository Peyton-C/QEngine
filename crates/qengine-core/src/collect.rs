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

use crate::error::{Error, Result};
use crate::guest::{self, SshTarget};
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
/// QEngine's Legacy unit runs Engine through start_legacy_engine.sh rather
/// than the vendor launcher, so Legacy firmware logs no reasons even where the
/// vendor script is on disk; systemd's lines about the unit still count.
fn quit_file_script(unit: &str) -> String {
    format!("u={}\n", guest::shell_quote(unit))
        + r#"echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
f=/tmp/engine-quit-reason
if [ -e "$f" ] || [ -L "$f" ]; then
  if [ -r "$f" ]; then echo quit_file=present; echo "quit_hex=$(head -c 4096 "$f" | od -An -tx1 | tr -d ' \n')"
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
    let mut journal_live = false;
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
    let coverage = json!({
        "journal": if journal_live { "live" } else if stream_has { "stream_only" } else { "none" },
        "stream": stream_has,
        "launcher": launcher,
        "boots": r.boots,
        "unsupported": launcher.as_str().is_some_and(|l| l != "logs_quit_reasons"),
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
