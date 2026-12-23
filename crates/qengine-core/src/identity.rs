//! Build identity, and what ties a running guest to it.
//!
//! Every build writes one manifest, build-info.json, beside instance.env and as
//! /usr/share/qengine/build-info.json in the guest
//! (scripts/build_scripts/build_info.py). This module reads it as data. It never
//! works out a build's revision from the checkout qengine runs from: that is
//! the runtime's own identity, compiled in, and reported beside the build's.
//!
//! Once a session has guest access, one guest command reads the guest's copy of
//! the manifest, MONTERO's log and the health collector's snapshot. From them:
//!
//! - the guest's manifest against the instance's: the same, another build's
//!   (stale), or the same build ID with different contents (mismatch);
//! - the mods the live Engine registered, by PID and start time, against the
//!   mods and digests the manifest lists, and which of them initialized;
//! - the probe's observations, on the collector's clock alone, told apart from
//!   a collector that stopped.

use crate::envelope::QENGINE_VERSION;
use crate::error::Result;
use crate::guest::{self, GuestProc, SshTarget};
use crate::session::Record;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

pub const SCHEMA: &str = "qengine.build-info";
pub const SCHEMA_VERSION: u64 = 1;
pub const GUEST_MANIFEST: &str = "/usr/share/qengine/build-info.json";
pub const COLLECTOR: &str = "/root/healthcollector";
pub const COLLECTOR_UNIT: &str = "qengine-health.service";
/// How old the collector's last write may be before it counts as stopped. It
/// writes at least twice a second.
pub const COLLECTOR_STALL: Duration = Duration::from_secs(3);
/// How old the last sample may be before the UI counts as stale, by default.
/// The probe sends twice a second.
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(3);
/// The shortest stale threshold: the collector writes every 500 ms, so below
/// a second a late write of its own could not be told from a stale heartbeat.
pub const MIN_STALE_AFTER: Duration = Duration::from_secs(1);

/// The QEngine this process is, as it was compiled: the execution host's
/// side of a session's identity, never the build's.
pub fn runtime_build() -> Value {
    let rev = option_env!("QENGINE_GIT_REVISION").filter(|s| !s.is_empty());
    json!({
        "qengine_version": QENGINE_VERSION,
        "git_revision": rev,
        "git_dirty": match option_env!("QENGINE_GIT_DIRTY") {
            Some("1") => json!(true),
            Some("0") => json!(false),
            _ => Value::Null,
        },
        "source": if rev.is_some() { "compiled_in" } else { "unknown" },
    })
}

/// Why a manifest cannot be taken as one, or nothing.
pub fn invalid(m: &Value) -> Option<String> {
    if m["schema"] != SCHEMA {
        return Some(format!("schema is {}, not {SCHEMA}", m["schema"]));
    }
    match m["schema_version"].as_u64() {
        Some(v) if v <= SCHEMA_VERSION => {}
        v => {
            return Some(format!(
                "schema_version {v:?} is newer than this qengine reads ({SCHEMA_VERSION})"
            ));
        }
    }
    if m["build_id"].as_str().is_none_or(str::is_empty) {
        return Some("no build_id".into());
    }
    if m.get("draft").is_some_and(|d| d != &Value::Bool(false)) {
        return Some("a draft, never finished by its build".into());
    }
    None
}

/// The parts of a manifest a report leads with.
pub fn summary(m: &Value) -> Value {
    let f = &m["firmware"];
    let b = &m["build"];
    let feat = &m["features"];
    json!({
        "build_id": m["build_id"],
        "product_code": f["product_code"],
        "architecture": f["architecture"],
        "release": f["release"],
        "image_sha256": f["image_sha256"],
        "qengine_version": b["qengine_version"],
        "git_revision": b["git_revision"],
        "git_dirty": b["git_dirty"],
        "built_at": b["built_at"],
        "profile": b["profile"],
        "montero": feat["montero"]["effective"],
        "mods": feat["mods"].as_array().map(|a| a.iter().map(|m| m["id"].clone()).collect::<Vec<_>>()),
        "health_probes": feat["health_probes"]["state"],
        "settings_entry": feat["settings_entry"]["state"],
    })
}

/// The instance's manifest, as inspect reports it: present, unknown for an
/// instance built before build identity, unreadable or invalid. Reads one
/// file and writes nothing.
pub fn read_instance_manifest(dir: &Path) -> Value {
    let path = dir.join("build-info.json");
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => match invalid(&v) {
                None => json!({
                    "status": "present",
                    "path": path,
                    "build_id": v["build_id"],
                    "summary": summary(&v),
                    "manifest": v,
                }),
                Some(why) => json!({ "status": "invalid", "path": path, "error": why, "manifest": v }),
            },
            Err(e) => json!({ "status": "invalid", "path": path, "error": e.to_string() }),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({
            "status": "unknown",
            "note": "no build-info.json: built before build identity, or by a run that kept an older rootfs",
        }),
        Err(e) => json!({ "status": "unreadable", "path": path, "error": e.to_string() }),
    }
}

/// The manifest itself, when the instance has a valid one.
pub fn manifest_of(read: &Value) -> Option<&Value> {
    (read["status"] == "present").then(|| &read["manifest"])
}

/// The build a session ran, as read_instance_manifest reports it: the copy
/// the session recorded when it started, which no later rebuild of the
/// instance changes. A session from before build identity recorded none, and
/// is reported as unknown rather than as whatever the instance has been
/// rebuilt into since.
pub fn session_manifest(r: &Record) -> Value {
    let recorded = &r.identity["instance_build"];
    if recorded["status"].is_string() && (recorded["status"] != "present" || recorded["manifest"].is_object()) {
        let mut v = recorded.clone();
        v["source"] = json!("session");
        v
    } else {
        json!({
            "status": "unknown",
            "source": "not_recorded",
            "note": "the session started before qengine recorded the build it ran",
        })
    }
}

// ---- the guest -------------------------------------------------------------

/// A file in the guest as one probe saw it.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestFile {
    Missing,
    Unreadable,
    Present(Vec<u8>),
    /// The probe did not get as far as reading it.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct GuestIdentity {
    pub boot_id: Option<String>,
    pub manifest: GuestFile,
    /// MONTERO's registration and autoload lines, None when it has no log.
    pub montero_log: Option<Vec<String>>,
    /// Mappings of montero.so in the given Engine process, None when unknown.
    pub maps_montero: Option<u32>,
    pub collector_installed: bool,
    /// `healthcollector snapshot`, parsed.
    pub snapshot: Option<Value>,
    /// systemd's view of the collector's unit.
    pub collector_unit: Option<Value>,
    /// The given application PID's start time and executable as this probe found
    /// them, None when no PID was given or it has gone.
    pub engine_check: Option<(u64, String)>,
}

impl GuestIdentity {
    /// Whether the application a unit probe saw in `boot_id` was still that
    /// process when this probe ran: same boot, PID, start time and executable.
    pub fn engine_still(&self, e: &GuestProc, boot_id: &str) -> bool {
        self.boot_id
            .as_deref()
            .is_some_and(|b| b.replace('-', "") == boot_id.replace('-', ""))
            && self
                .engine_check
                .as_ref()
                .is_some_and(|(start, exe)| *start == e.start_ticks && *exe == e.exe)
    }
}

/// One POSIX sh script for everything identity needs from the guest, in the
/// tools Engine OS ships. The manifest is JSON text and goes as it is, between
/// two marker lines: BusyBox's od on 5.3.0 has neither -A nor -t, so a hex
/// dump would need a tool not every release has.
pub fn guest_script(engine_pid: Option<i32>) -> String {
    let mut s = format!(
        "m={}\nc={}\nu={}\n",
        guest::shell_quote(GUEST_MANIFEST),
        guest::shell_quote(COLLECTOR),
        guest::shell_quote(COLLECTOR_UNIT)
    );
    s += r#"echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
if [ -e "$m" ] || [ -L "$m" ]; then
  if [ -r "$m" ]; then echo manifest_begin; cat "$m"; echo; echo manifest_end; else echo manifest=unreadable; fi
else echo manifest=missing; fi
l=/tmp/montero.log
if [ -r "$l" ]; then
  echo montero_log=present
  grep -E '^montero: (registered|FAILED to register|autoloaded|autoload [^ ]+ failed|no mods in|searched) ' "$l" | tail -n 1024 | sed 's/^/montero_line=/'
else echo montero_log=missing; fi
if [ -x "$c" ]; then
  echo collector=installed
  echo "snapshot=$("$c" snapshot | tr -d '\n')"
  echo "collector_unit=$(systemctl show "$u" -p ActiveState -p SubState -p MainPID -p NRestarts | tr '\n' ' ')"
else echo collector=absent; fi
"#;
    if let Some(pid) = engine_pid {
        s += &format!(
            "if [ -r /proc/{pid}/maps ]; then echo \"maps_montero=$(grep -c '/montero\\.so' /proc/{pid}/maps)\"; fi\n\
             s=$(sed 's/.*) //' /proc/{pid}/stat 2>/dev/null | cut -d' ' -f20); e=$(readlink /proc/{pid}/exe 2>/dev/null)\n\
             [ -z \"$s\" ] || echo \"engine_check=$s $e\"\n"
        );
    }
    s += "true\n";
    s
}

pub fn parse_guest(text: &str) -> GuestIdentity {
    let mut g = GuestIdentity {
        boot_id: None,
        manifest: GuestFile::Unknown,
        montero_log: None,
        maps_montero: None,
        collector_installed: false,
        snapshot: None,
        collector_unit: None,
        engine_check: None,
    };
    let mut lines = Vec::new();
    let mut log_seen = false;
    let mut manifest: Option<Vec<&str>> = None;
    for line in text.lines() {
        if let Some(m) = &mut manifest {
            if line == "manifest_end" {
                g.manifest = GuestFile::Present(m.join("\n").trim_end().as_bytes().to_vec());
                manifest = None;
            } else {
                m.push(line);
            }
            continue;
        }
        if line == "manifest_begin" {
            manifest = Some(Vec::new());
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "boot_id" => g.boot_id = Some(v.trim().to_string()).filter(|s| !s.is_empty()),
            "manifest" if v == "missing" => g.manifest = GuestFile::Missing,
            "manifest" => g.manifest = GuestFile::Unreadable,
            "montero_log" => log_seen = v == "present",
            "montero_line" => lines.push(v.to_string()),
            "collector" => g.collector_installed = v == "installed",
            "snapshot" => g.snapshot = serde_json::from_str(v).ok(),
            "collector_unit" => {
                let mut o = serde_json::Map::new();
                for kv in v.split_whitespace() {
                    if let Some((a, b)) = kv.split_once('=') {
                        o.insert(a.to_string(), json!(b));
                    }
                }
                g.collector_unit = Some(Value::Object(o));
            }
            "maps_montero" => g.maps_montero = v.trim().parse().ok(),
            "engine_check" => {
                if let Some((s, e)) = v.split_once(' ')
                    && let Ok(s) = s.parse()
                {
                    g.engine_check = Some((s, e.trim().to_string()));
                }
            }
            _ => {}
        }
    }
    if log_seen {
        g.montero_log = Some(lines);
    }
    g
}

/// Read the guest's side of identity over guest access.
pub fn probe(r: &Record, t: &SshTarget, engine_pid: Option<i32>, deadline: Instant) -> Result<GuestIdentity> {
    let out = guest::run(r, t, &guest_script(engine_pid), deadline, 4 << 20)?;
    if out.exit_code != 0 {
        return Err(crate::Error::new(
            crate::Status::GuestFailure,
            "identity_probe_failed",
            format!("the identity probe exited {}: {}", out.exit_code, out.stderr.trim()),
        ));
    }
    Ok(parse_guest(&out.stdout))
}

// ---- the guest's manifest --------------------------------------------------

/// The guest's manifest against the instance's.
///
/// match: the same build and contents. stale_build_id: the guest runs another
/// build's rootfs than the instance records. mismatch: the same build ID with
/// different contents, or a guest copy that is not a manifest. missing_in_guest,
/// unreadable_in_guest: the instance has a manifest the guest does not show.
/// instance_unknown: the instance has none (built before build identity) and
/// the guest says which build it is. unknown: neither says.
pub fn manifest_check(instance: &Value, guest: &GuestFile, session_build_id: Option<&str>) -> Value {
    let inst = manifest_of(instance);
    let inst_id = inst.and_then(|m| m["build_id"].as_str());
    let (guest_status, guest_manifest) = match guest {
        GuestFile::Present(b) => match serde_json::from_slice::<Value>(b) {
            Ok(v) => match invalid(&v) {
                None => ("present", Some(v)),
                Some(_) => ("invalid", Some(v)),
            },
            Err(_) => ("invalid", None),
        },
        GuestFile::Missing => ("missing", None),
        GuestFile::Unreadable => ("unreadable", None),
        GuestFile::Unknown => ("not_read", None),
    };
    let guest_id = guest_manifest
        .as_ref()
        .filter(|_| guest_status == "present")
        .and_then(|m| m["build_id"].as_str().map(str::to_string));
    let (status, detail) = match (inst, guest_status) {
        (_, "not_read") => ("unknown", "the guest's manifest was not read".to_string()),
        (None, _) if matches!(instance["status"].as_str(), Some("invalid" | "unreadable")) => (
            "instance_invalid",
            format!(
                "the instance's build-info.json is {}: {}",
                instance["status"].as_str().unwrap_or("?"),
                instance["error"].as_str().unwrap_or("")
            ),
        ),
        (Some(_), "missing") => (
            "missing_in_guest",
            format!(
                "the instance records build {} and the guest has no {GUEST_MANIFEST}",
                inst_id.unwrap_or("?")
            ),
        ),
        (Some(_), "unreadable") => (
            "unreadable_in_guest",
            format!("{GUEST_MANIFEST} cannot be read in the guest"),
        ),
        (_, "invalid") => (
            "mismatch",
            format!("{GUEST_MANIFEST} in the guest is not a valid manifest"),
        ),
        (Some(m), "present") => {
            let g = guest_manifest.as_ref().expect("present");
            if guest_id.as_deref() != inst_id {
                (
                    "stale_build_id",
                    format!(
                        "the guest runs build {}, and the instance records build {}",
                        guest_id.as_deref().unwrap_or("?"),
                        inst_id.unwrap_or("?")
                    ),
                )
            } else if g != m {
                (
                    "mismatch",
                    format!(
                        "build {} in the guest differs from the instance's manifest of that build",
                        inst_id.unwrap_or("?")
                    ),
                )
            } else {
                ("match", format!("build {}", inst_id.unwrap_or("?")))
            }
        }
        (None, "present") => (
            "instance_unknown",
            format!(
                "the instance has no manifest and the guest says build {}",
                guest_id.as_deref().unwrap_or("?")
            ),
        ),
        (None, _) => (
            "unknown",
            "neither the instance nor the guest has a manifest".to_string(),
        ),
        (Some(_), _) => ("unknown", String::new()),
    };
    let mut v = json!({
        "status": status,
        "detail": detail,
        "instance": { "status": instance["status"], "build_id": inst_id },
        "guest": { "status": guest_status, "build_id": guest_id },
    });
    // The build the session recorded when it started, which a later rebuild
    // of the instance cannot change.
    if let Some(s) = session_build_id {
        v["session_build_id"] = json!(s);
        if guest_id.as_deref().is_some_and(|g| g != s)
            && !matches!(status, "mismatch" | "missing_in_guest" | "unreadable_in_guest")
        {
            v["status"] = json!("stale_build_id");
            v["detail"] = json!(format!(
                "the session started on build {s}, and the guest now runs another"
            ));
        }
    }
    v
}

/// Whether a manifest check means the guest is not the build it should be.
pub fn manifest_bad(check: &Value) -> bool {
    matches!(
        check["status"].as_str(),
        Some("mismatch" | "stale_build_id" | "missing_in_guest" | "unreadable_in_guest" | "instance_invalid")
    )
}

// ---- MONTERO's registrations ----------------------------------------------

/// One line of MONTERO's log about a registration or an autoload.
#[derive(Debug, Clone, PartialEq)]
pub struct LogEvent {
    /// registered, register_failed, autoloaded, autoload_failed, no_mods
    pub kind: &'static str,
    /// The .rcc path, autoload URL or name, or directory.
    pub subject: String,
    pub pid: Option<i32>,
    pub start_ticks: Option<u64>,
    pub sha256: Option<String>,
}

pub fn parse_log_line(line: &str) -> Option<LogEvent> {
    let l = line.strip_prefix("montero: ")?;
    let (kind, rest) = if let Some(r) = l.strip_prefix("registered ") {
        ("registered", r)
    } else if let Some(r) = l.strip_prefix("FAILED to register ") {
        ("register_failed", r)
    } else if let Some(r) = l.strip_prefix("autoloaded ") {
        ("autoloaded", r)
    } else if let Some(r) = l.strip_prefix("no mods in ") {
        ("no_mods", r)
    } else if let Some(r) = l.strip_prefix("searched ") {
        ("searched", r)
    } else {
        let r = l.strip_prefix("autoload ").filter(|r| r.contains(" failed"))?;
        ("autoload_failed", r)
    };
    // Lines from before MONTERO logged its process carry no pid=: kept, but
    // they cannot be given to any one Engine.
    let (subject, fields) = match rest.find(" pid=") {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let subject = subject.strip_suffix(" failed").unwrap_or(subject).to_string();
    let mut e = LogEvent {
        kind,
        subject,
        pid: None,
        start_ticks: None,
        sha256: None,
    };
    for tok in fields.split([' ', ':']) {
        if let Some(v) = tok.strip_prefix("pid=") {
            e.pid = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("start=") {
            e.start_ticks = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("sha256=") {
            e.sha256 = Some(v.to_string());
        }
    }
    Some(e)
}

/// The mods the live Engine registered, against the manifest.
///
/// A mod is verified when each of its files was registered by this Engine
/// process, by PID and start time, with the manifest's digest. A digest that
/// differs, a failed registration or a registration the manifest does not list
/// is a mismatch. A file with no line for this process is inconclusive: the
/// load could not be checked, which is not the same as a load that went wrong.
/// Initialization, the mod's autoload components created, and fresh probe
/// observations are reported separately: a registered mod need not have
/// initialized, and an initialized one need not be sending.
pub fn registrations(
    manifest: Option<&Value>,
    log: Option<&[String]>,
    engine: Option<&GuestProc>,
    maps_montero: Option<u32>,
    collector_present: bool,
) -> Value {
    let Some(m) = manifest else {
        return json!({ "status": "unknown", "reason": "no build manifest to compare with" });
    };
    let events: Vec<LogEvent> = log
        .unwrap_or_default()
        .iter()
        .filter_map(|l| parse_log_line(l))
        .collect();
    let mine: Vec<&LogEvent> = match engine {
        Some(e) => events
            .iter()
            .filter(|ev| ev.pid == Some(e.pid) && ev.start_ticks == Some(e.start_ticks))
            .collect(),
        None => Vec::new(),
    };
    let engine_v = engine.map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks }));
    let montero = m["features"]["montero"]["effective"] == true;
    let mut problems: Vec<String> = Vec::new();
    if !montero {
        // An uninstrumented build is only that once neither MONTERO in the
        // live Engine nor a health collector in the guest is seen.
        let loaded = !mine.is_empty() || maps_montero.is_some_and(|n| n > 0);
        if collector_present {
            problems.push("the guest has a health collector, and the build has none".into());
        }
        if loaded {
            problems.push("MONTERO is loaded in Engine, and the build has none".into());
        }
        let status = if loaded || collector_present {
            "mismatch"
        } else if engine.is_none() || maps_montero.is_none() {
            problems.push("no live Engine's mappings to check for MONTERO".into());
            "inconclusive"
        } else {
            "uninstrumented"
        };
        return json!({
            "status": status,
            "expected": "no MONTERO",
            "engine": engine_v,
            "maps_montero": maps_montero,
            "log": if log.is_some() { "present" } else { "missing" },
            "problems": problems,
        });
    }
    if engine.is_none() {
        problems.push("no live Engine to attribute registrations to".into());
    }
    if log.is_none() {
        problems.push("MONTERO has no log in the guest".into());
    }
    // A log from an earlier Engine proves nothing about this one: the live
    // process must map the loader and its log must say it finished
    // searching, or what it registered, even nothing, is unverified.
    let searched = mine.iter().any(|e| e.kind == "searched");
    if !searched && engine.is_some() && log.is_some() {
        problems.push("MONTERO's log does not show this Engine's search for mods finishing".into());
    }
    let mapped = maps_montero.is_some_and(|n| n > 0);
    let unmapped = maps_montero == Some(0);
    if unmapped {
        problems.push("MONTERO is not mapped in the live Engine".into());
    } else if maps_montero.is_none() && engine.is_some() {
        problems.push("the live Engine's mappings could not be read".into());
    }
    let mut expected_paths = std::collections::BTreeSet::new();
    let mut mods = Vec::new();
    let mut any_mismatch = false;
    let mut any_unseen = false;
    for md in m["features"]["mods"].as_array().into_iter().flatten() {
        let id = md["id"].as_str().unwrap_or("?");
        let mut files = Vec::new();
        let mut reg = "registered";
        for f in md["files"].as_array().into_iter().flatten() {
            let path = f["path"].as_str().unwrap_or("");
            let want = f["sha256"].as_str().unwrap_or("");
            expected_paths.insert(path.to_string());
            let seen = mine
                .iter()
                .rev()
                .find(|e| (e.kind == "registered" || e.kind == "register_failed") && e.subject == path);
            let state = match seen {
                None => "not_seen",
                Some(e) if e.kind == "register_failed" => "failed",
                Some(e) if e.sha256.as_deref() == Some(want) => "registered",
                Some(_) => "digest_mismatch",
            };
            match state {
                "not_seen" => {
                    any_unseen = true;
                    if reg == "registered" {
                        reg = "not_seen";
                    }
                }
                "registered" => {}
                s => {
                    any_mismatch = true;
                    problems.push(format!("{path}: {s}"));
                    reg = s;
                }
            }
            files.push(json!({
                "path": path,
                "expected_sha256": want,
                "registered_sha256": seen.and_then(|e| e.sha256.clone()),
                "state": state,
            }));
        }
        let autoload: Vec<&str> = md["autoload"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let init = if autoload.is_empty() {
            "no_autoload"
        } else if autoload
            .iter()
            .all(|u| mine.iter().any(|e| e.kind == "autoloaded" && e.subject == *u))
        {
            "initialized"
        } else if autoload.iter().any(|u| {
            let name = u.rsplit('/').next().unwrap_or(u);
            mine.iter().any(|e| e.kind == "autoload_failed" && e.subject == name)
        }) {
            "failed"
        } else {
            "not_seen"
        };
        mods.push(json!({ "id": id, "registration": reg, "initialization": init, "files": files }));
    }
    let unexpected: Vec<Value> = mine
        .iter()
        .filter(|e| e.kind == "registered" && !expected_paths.contains(&e.subject))
        .map(|e| json!({ "path": e.subject, "sha256": e.sha256 }))
        .collect();
    if !unexpected.is_empty() {
        any_mismatch = true;
        problems.push(format!(
            "{} registration(s) the manifest does not list",
            unexpected.len()
        ));
    }
    let status = if any_mismatch || unmapped {
        "mismatch"
    } else if engine.is_none() || log.is_none() || any_unseen || !mapped || !searched {
        "inconclusive"
    } else {
        "verified"
    };
    let initialization = if mods.iter().any(|m| m["initialization"] == "failed") {
        "failed"
    } else if mods.iter().all(|m| m["initialization"] != "not_seen") {
        "complete"
    } else {
        "incomplete"
    };
    json!({
        "status": status,
        "engine": engine_v,
        "maps_montero": maps_montero,
        "log": if log.is_some() { "present" } else { "missing" },
        "mods": mods,
        "unexpected": unexpected,
        "initialization": initialization,
        "unattributed_lines": events.iter().filter(|e| e.pid.is_none()).count(),
        "problems": problems,
    })
}

// ---- the health probe ------------------------------------------------------

/// What the probe and its collector say, as health reports it.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub collector: (&'static str, Value),
    pub ui_responsiveness: (&'static str, Value),
    pub initialization: (&'static str, Value),
}

/// What stands for MONTERO's observations on a family other than Engine, which
/// is the only application it loads into.
pub fn not_engine(family: &str) -> Value {
    json!({ "status": "unsupported", "reason": format!("MONTERO loads into Engine, and {family} does not run it") })
}

impl ProbeReport {
    pub fn not_engine(family: &str) -> ProbeReport {
        let no = || ("unsupported", not_engine(family));
        ProbeReport {
            collector: no(),
            ui_responsiveness: no(),
            initialization: no(),
        }
    }
}

fn ns(v: &Value) -> Option<i128> {
    v.as_i64().map(i128::from)
}

/// Where a restored guest's own samples start.
#[derive(Debug, Clone, PartialEq)]
pub struct Resumed {
    /// Guest uptime when it resumed, the clock the collector keeps.
    pub uptime_ns: u64,
    /// The last sample before the snapshot, and the generation it was of.
    pub seq: Option<i64>,
    pub generation: Value,
    /// MONTERO_SESSION in the guest, the origin's and not this session's ID.
    pub channel: String,
}

impl Resumed {
    pub fn of(r: &Record) -> Option<Resumed> {
        let v = r.restored()?;
        let c = v
            .baseline
            .as_ref()
            .and_then(|b| b.collector.clone())
            .unwrap_or_default();
        Some(Resumed {
            uptime_ns: guest::resumed_at_uptime(r).unwrap_or(0),
            seq: c["seq"].as_i64(),
            generation: c["generation"].clone(),
            channel: r.channel().to_string(),
        })
    }

    /// Whether the generation's last sample is still one of the origin's.
    fn origins(&self, g: &Value) -> bool {
        ns(&g["last_rx_mono_ns"]).is_none_or(|l| l <= i128::from(self.uptime_ns))
            || (g["gen"] == self.generation && g["last_seq"].as_i64() <= self.seq)
    }
}

/// Evaluate the collector's snapshot against the live Engine.
///
/// Unsupported: this build has no probe, or the instance has no manifest to
/// say. Disabled: the profile asks for one and MONTERO was turned off. The
/// collector not running, or not writing, leaves both observations unavailable
/// with that reason, never stale: a heartbeat gone quiet cannot tell a stalled
/// UI from a stopped collector. Awaiting first sample: the collector runs and
/// has nothing from the live Engine yet, including after an Engine restart,
/// whose earlier samples are discarded, and after a restore, whose samples from
/// before it are the origin's. Stale: the live Engine's last sample is
/// older than `stale_after`. Every age is on the collector's clock.
pub fn evaluate_probe(
    manifest: Option<&Value>,
    guest: &GuestIdentity,
    engine: Option<&GuestProc>,
    earlier: Option<&GuestIdentity>,
    stale_after: Duration,
    resumed: Option<&Resumed>,
) -> ProbeReport {
    let both = |status: &'static str, detail: Value| ProbeReport {
        collector: (status, detail.clone()),
        ui_responsiveness: (status, detail.clone()),
        initialization: (status, detail),
    };
    let Some(m) = manifest else {
        return both(
            "unsupported",
            json!({ "reason": "the instance has no build manifest, so whether it has a probe is unknown" }),
        );
    };
    let hp = &m["features"]["health_probes"];
    let without = |status: &'static str, detail: Value| {
        let mut r = both(status, detail);
        // A build without the probe has no collector either; one there
        // anyway means the guest is not the build it claims.
        if guest.collector_installed {
            r.collector = (
                "failed",
                json!({ "reason": "unexpected_collector", "message": "the guest has a health collector, and the build has none" }),
            );
        }
        r
    };
    match hp["state"].as_str() {
        Some("effective") => {}
        Some("disabled") => return without("disabled", json!({ "reason": hp["reason"] })),
        s => {
            let reason = hp["reason"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("this build has no health probe ({})", s.unwrap_or("not recorded")));
            return without("unsupported", json!({ "reason": reason }));
        }
    }
    if !guest.collector_installed {
        return both(
            "unavailable",
            json!({ "reason": "collector_missing", "message": "the manifest has a health collector and the guest does not" }),
        );
    }
    let unit = guest.collector_unit.clone().unwrap_or(Value::Null);
    let Some(snap) = &guest.snapshot else {
        return both(
            "unavailable",
            json!({ "reason": "collector_unanswered", "message": "the collector's snapshot could not be read", "unit": unit }),
        );
    };
    let now = ns(&snap["now_mono_ns"]);
    let state = &snap["state"];
    if state.is_null() {
        // The collector removes its state when it stops.
        return both(
            "unavailable",
            json!({
                "reason": "collector_stopped",
                "message": "the health collector is not running, so a missing heartbeat says nothing about Engine's UI",
                "snapshot_error": snap["error"],
                "unit": unit,
            }),
        );
    }
    let c = &state["collector"];
    let written_age = now.zip(ns(&c["written_mono_ns"])).map(|(n, w)| n - w);
    let unit_pid = unit["MainPID"].as_str().and_then(|p| p.parse::<i64>().ok());
    let mut collector_detail = json!({
        "pid": c["pid"],
        "channel": c["channel"],
        "up_ms": now.zip(ns(&c["started_mono_ns"])).map(|(n, s)| (n - s) / 1_000_000),
        "written_age_ms": written_age.map(|a| a / 1_000_000),
        "received": state["received"],
        "generations": state["generations"],
        "rejected": state["rejected"],
        "unit": unit,
    });
    if let Some(v) = resumed {
        collector_detail["expected_session"] = json!(v.channel);
        // @montero/SESSION/qengine/health, or without the session where the
        // guest has none.
        let session = c["channel"]
            .as_str()
            .and_then(|s| s.strip_prefix("@montero/")?.strip_suffix("/qengine/health"));
        if session.is_some_and(|s| s != v.channel) {
            collector_detail["reason"] = json!("collector_channel");
            collector_detail["message"] = json!("the collector listens for another session than the snapshot's");
            return both("failed", collector_detail);
        }
    }
    // The earlier look, when it is of this same collector process in this
    // boot and long enough ago for it to have written at least twice since.
    let earlier_state = earlier
        .and_then(|x| x.snapshot.as_ref())
        .filter(|s| {
            now.zip(ns(&s["now_mono_ns"]))
                .is_some_and(|(n, t)| n - t >= 1_500_000_000)
        })
        .map(|s| &s["state"])
        .filter(|es| es["collector"]["pid"] == c["pid"] && es["collector"]["boot_id"] == c["boot_id"]);
    let stopped_writing =
        earlier_state.is_some_and(|es| ns(&es["collector"]["written_mono_ns"]) >= ns(&c["written_mono_ns"]));
    // The collector must have written more recently than a heartbeat could
    // go stale, or a quiet heartbeat may be its silence rather than the UI's.
    let stale_after = stale_after.max(MIN_STALE_AFTER);
    let stall = COLLECTOR_STALL.min(stale_after);
    let stalled = written_age.is_none_or(|a| a > stall.as_nanos() as i128)
        || stopped_writing
        || unit_pid.is_some_and(|p| Some(p) != c["pid"].as_i64())
        || c["boot_id"]
            .as_str()
            .zip(guest.boot_id.as_deref())
            .is_some_and(|(a, b)| a != b);
    if stalled {
        let mut d = collector_detail.clone();
        d["reason"] = json!("collector_stalled");
        d["message"] =
            json!("the health collector has stopped writing, so a missing heartbeat says nothing about Engine's UI");
        return both("unavailable", d);
    }
    let collector = ("ok", collector_detail);
    let g = &state["generation"];
    let Some(e) = engine else {
        let d = json!({ "reason": "no_live_engine", "message": "no live Engine to take samples from" });
        return ProbeReport {
            collector,
            ui_responsiveness: ("unavailable", d.clone()),
            initialization: ("unavailable", d),
        };
    };
    if g.is_null() || g["pid"].as_i64() != Some(e.pid as i64) || g["start_ticks"].as_u64() != Some(e.start_ticks) {
        let mut d = json!({
            "reason": "awaiting_first_sample",
            "engine": { "pid": e.pid, "start_ticks": e.start_ticks },
        });
        if !g.is_null() {
            d["discarded"] = json!({ "pid": g["pid"], "start_ticks": g["start_ticks"], "last_seq": g["last_seq"] });
            d["message"] = json!("the collector's samples are from an Engine that is no longer the live one");
        }
        return ProbeReport {
            collector,
            ui_responsiveness: ("awaiting_first_sample", d.clone()),
            initialization: ("awaiting_first_sample", d),
        };
    }
    if resumed.is_some_and(|v| v.origins(g)) {
        let d = json!({
            "reason": "awaiting_first_sample",
            "engine": { "pid": e.pid, "start_ticks": e.start_ticks },
            "discarded": { "pid": g["pid"], "start_ticks": g["start_ticks"], "last_seq": g["last_seq"] },
            "message": "the collector's samples are from before the guest was resumed",
        });
        return ProbeReport {
            collector,
            ui_responsiveness: ("awaiting_first_sample", d.clone()),
            initialization: ("awaiting_first_sample", d),
        };
    }
    let age = now.zip(ns(&g["last_rx_mono_ns"])).map(|(n, l)| n - l);
    // The sequence across the window, when the earlier look was long enough
    // ago for the timer to have fired at least twice in between.
    let advanced = earlier_state
        .map(|s| &s["generation"])
        .filter(|eg| eg["gen"] == g["gen"] && eg["pid"] == g["pid"] && eg["start_ticks"] == g["start_ticks"])
        .and_then(|eg| Some(g["last_seq"].as_i64()? - eg["last_seq"].as_i64()?));
    let fresh = age.is_some_and(|a| a <= stale_after.as_nanos() as i128);
    let ui_detail = json!({
        "engine": { "pid": e.pid, "start_ticks": e.start_ticks },
        "generation": g["gen"],
        "last_seq": g["last_seq"],
        "sample_age_ms": age.map(|a| a / 1_000_000),
        "stale_after_ms": stale_after.as_millis(),
        "advanced_by": advanced,
        "accepted": g["accepted"],
        "gaps": g["gaps"],
        "missed": g["missed"],
        "since_first_sample_ms": now.zip(ns(&g["first_rx_mono_ns"])).map(|(n, f)| (n - f) / 1_000_000),
        "clock": "collector_monotonic",
    });
    // A stale heartbeat is the UI's only once the collector is seen writing
    // after the heartbeat went stale; before that it may be the collector's
    // own silence.
    let collector_past_deadline = ns(&c["written_mono_ns"])
        .zip(ns(&g["last_rx_mono_ns"]))
        .is_some_and(|(w, l)| w >= l + stale_after.as_nanos() as i128);
    // The same sequence as the earlier look counts against the UI only if
    // the collector kept writing across the window, not if it froze early in
    // it.
    let collector_wrote_across = earlier_state
        .and_then(|es| ns(&es["collector"]["written_mono_ns"]))
        .zip(ns(&c["written_mono_ns"]))
        .is_some_and(|(before, after)| after - before >= 1_500_000_000);
    if (!fresh && !collector_past_deadline) || (fresh && advanced == Some(0) && !collector_wrote_across) {
        let mut d = ui_detail.clone();
        d["reason"] = json!("collector_unconfirmed");
        d["message"] = json!(
            "the heartbeat is stale and the collector has not written since it went stale, so it may be the collector's silence"
        );
        return ProbeReport {
            collector,
            ui_responsiveness: ("unavailable", d.clone()),
            initialization: ("unavailable", d),
        };
    }
    let ui_status = if !fresh {
        "stale"
    } else if advanced == Some(0) {
        // Fresh by age and yet the same sequence as the earlier look.
        "stale"
    } else {
        "ok"
    };
    let i = &g["init"];
    let missing: Vec<&str> = ["root", "window", "visible", "planck"]
        .into_iter()
        .filter(|k| i[*k].as_i64() != Some(1))
        .chain((i["decks"].as_i64().unwrap_or(0) < 1).then_some("decks"))
        .collect();
    let init_status = if ui_status == "stale" {
        "stale"
    } else if missing.is_empty() {
        "ok"
    } else {
        "failed"
    };
    let init_detail = json!({
        "engine": { "pid": e.pid, "start_ticks": e.start_ticks },
        "objects": i,
        "missing": missing,
        "sample_age_ms": age.map(|a| a / 1_000_000),
    });
    ProbeReport {
        collector,
        ui_responsiveness: (ui_status, ui_detail),
        initialization: (init_status, init_detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(montero: bool, probes: &str) -> Value {
        json!({
            "schema": SCHEMA, "schema_version": 1, "build_id": "b1",
            "firmware": { "product_code": "JP24" },
            "build": { "profile": "ci" },
            "features": {
                "montero": { "effective": montero },
                "health_probes": { "state": probes, "reason": if probes == "effective" { Value::Null } else { json!("ci-minimal is the uninstrumented reference") } },
                "mods": if montero { json!([{
                    "id": "qengine-health",
                    "files": [{ "path": "/usr/share/qengine/montero-mods/qengine-health/qengine-health.rcc", "sha256": "aa" }],
                    "autoload": ["qrc:/montero/autoload/qengine-health.qml"],
                }]) } else { json!([]) },
            },
        })
    }

    fn engine() -> GuestProc {
        GuestProc {
            pid: 420,
            start_ticks: 900,
            exe: "/usr/Engine/Engine".into(),
        }
    }

    #[test]
    fn manifests() {
        let dir = std::env::temp_dir().join(format!("qengine-identity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_instance_manifest(&dir)["status"], "unknown");
        let m = manifest(true, "effective");
        std::fs::write(dir.join("build-info.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        let read = read_instance_manifest(&dir);
        assert_eq!(read["status"], "present");
        assert_eq!(read["build_id"], "b1");
        let bytes = serde_json::to_vec(&m).unwrap();
        assert_eq!(
            manifest_check(&read, &GuestFile::Present(bytes.clone()), None)["status"],
            "match"
        );
        let mut other = m.clone();
        other["build_id"] = json!("b0");
        assert_eq!(
            manifest_check(&read, &GuestFile::Present(serde_json::to_vec(&other).unwrap()), None)["status"],
            "stale_build_id"
        );
        let mut changed = m.clone();
        changed["build"]["profile"] = json!("desktop");
        assert_eq!(
            manifest_check(&read, &GuestFile::Present(serde_json::to_vec(&changed).unwrap()), None)["status"],
            "mismatch"
        );
        assert_eq!(
            manifest_check(&read, &GuestFile::Missing, None)["status"],
            "missing_in_guest"
        );
        assert_eq!(
            manifest_check(&read, &GuestFile::Present(b"{".to_vec()), None)["status"],
            "mismatch"
        );
        // The session started on another build than the guest now runs.
        assert_eq!(
            manifest_check(&read, &GuestFile::Present(bytes), Some("b9"))["status"],
            "stale_build_id"
        );
        let mut draft = m.clone();
        draft["draft"] = json!(true);
        std::fs::write(dir.join("build-info.json"), serde_json::to_vec(&draft).unwrap()).unwrap();
        assert_eq!(read_instance_manifest(&dir)["status"], "invalid");
        std::fs::write(dir.join("build-info.json"), b"not json").unwrap();
        let read = read_instance_manifest(&dir);
        assert_eq!(read["status"], "invalid");
        // A corrupt manifest is a failure, not an instance from before them.
        let guest = GuestFile::Present(serde_json::to_vec(&m).unwrap());
        let check = manifest_check(&read, &guest, None);
        assert_eq!(check["status"], "instance_invalid");
        assert!(manifest_bad(&check));
        std::fs::remove_file(dir.join("build-info.json")).unwrap();
        let read = read_instance_manifest(&dir);
        assert_eq!(manifest_check(&read, &guest, None)["status"], "instance_unknown");
        // The guest runs another build than the session started on, whatever
        // the instance now says.
        assert_eq!(manifest_check(&read, &guest, Some("b9"))["status"], "stale_build_id");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn log_lines() {
        let e =
            parse_log_line("montero: registered /usr/share/qengine/montero-mods/a/a.rcc pid=420 start=900 sha256=aa")
                .unwrap();
        assert_eq!(e.kind, "registered");
        assert_eq!(e.subject, "/usr/share/qengine/montero-mods/a/a.rcc");
        assert_eq!(
            (e.pid, e.start_ticks, e.sha256.as_deref()),
            (Some(420), Some(900), Some("aa"))
        );
        let e = parse_log_line("montero: autoload x.qml failed pid=420 start=900: qrc:/x.qml:3 error").unwrap();
        assert_eq!(
            (e.kind, e.subject.as_str(), e.pid),
            ("autoload_failed", "x.qml", Some(420))
        );
        let e = parse_log_line("montero: registered /root/montero/mods/flx10/flx10.rcc").unwrap();
        assert_eq!(e.pid, None, "a line from before MONTERO logged its process");
        assert!(parse_log_line("montero: QQuickView::setSource(qrc:/main.qml)").is_none());
    }

    const SEARCHED: &str = "montero: searched /usr/share/qengine/montero-mods pid=420 start=900";

    /// The lines, then the search finishing for Engine 420 at 900.
    fn reg(lines: &[&str], e: Option<&GuestProc>) -> Value {
        let mut lines: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        lines.push(SEARCHED.into());
        registrations(Some(&manifest(true, "effective")), Some(&lines), e, Some(5), true)
    }

    #[test]
    fn registration_evidence() {
        let p = "/usr/share/qengine/montero-mods/qengine-health/qengine-health.rcc";
        let ok = format!("montero: registered {p} pid=420 start=900 sha256=aa");
        let init = "montero: autoloaded qrc:/montero/autoload/qengine-health.qml pid=420 start=900";
        let v = reg(&[&ok, init], Some(&engine()));
        assert_eq!(v["status"], "verified", "{v}");
        assert_eq!(v["mods"][0]["initialization"], "initialized");
        assert_eq!(v["initialization"], "complete");
        // Registered and never created: registration and initialization apart.
        let v = reg(&[&ok], Some(&engine()));
        assert_eq!(v["status"], "verified");
        assert_eq!(v["mods"][0]["initialization"], "not_seen");
        // Another digest.
        let v = reg(
            &[&format!("montero: registered {p} pid=420 start=900 sha256=bb")],
            Some(&engine()),
        );
        assert_eq!(v["status"], "mismatch");
        assert_eq!(v["mods"][0]["files"][0]["state"], "digest_mismatch");
        // A mod the manifest does not list.
        let v = reg(
            &[
                &ok,
                "montero: registered /data/mods/x/x.rcc pid=420 start=900 sha256=cc",
            ],
            Some(&engine()),
        );
        assert_eq!(v["status"], "mismatch");
        assert_eq!(v["unexpected"][0]["path"], "/data/mods/x/x.rcc");
        // An earlier Engine's registration, same PID, another start: not this one's.
        let v = reg(
            &[&format!("montero: registered {p} pid=420 start=100 sha256=aa")],
            Some(&engine()),
        );
        assert_eq!(v["status"], "inconclusive");
        assert_eq!(v["mods"][0]["files"][0]["state"], "not_seen");
        // No live Engine.
        assert_eq!(reg(&[&ok], None)["status"], "inconclusive");
        // A log without this Engine's search finishing.
        let lines = vec![ok.clone(), init.to_string()];
        let v = registrations(
            Some(&manifest(true, "effective")),
            Some(&lines),
            Some(&engine()),
            Some(5),
            true,
        );
        assert_eq!(v["status"], "inconclusive");
        // The loader alone: nothing expected, and still the search must show.
        let mut alone = manifest(true, "not_requested");
        alone["features"]["mods"] = json!([]);
        let old = vec![SEARCHED.replace("start=900", "start=100")];
        assert_eq!(
            registrations(Some(&alone), Some(&old), Some(&engine()), Some(5), false)["status"],
            "inconclusive"
        );
        let now = vec![SEARCHED.to_string()];
        assert_eq!(
            registrations(Some(&alone), Some(&now), Some(&engine()), Some(5), false)["status"],
            "verified"
        );
        // No log at all.
        let v = registrations(Some(&manifest(true, "effective")), None, Some(&engine()), Some(5), true);
        assert_eq!(v["status"], "inconclusive");
        // A log from an earlier Engine, and a live one without MONTERO mapped.
        let lines = vec![ok.clone(), init.to_string(), SEARCHED.to_string()];
        let m = manifest(true, "effective");
        assert_eq!(
            registrations(Some(&m), Some(&lines), Some(&engine()), Some(0), true)["status"],
            "mismatch"
        );
        assert_eq!(
            registrations(Some(&m), Some(&lines), Some(&engine()), None, true)["status"],
            "inconclusive"
        );
        // Uninstrumented builds.
        let m = manifest(false, "not_requested");
        assert_eq!(
            registrations(Some(&m), None, Some(&engine()), Some(0), false)["status"],
            "uninstrumented"
        );
        assert_eq!(
            registrations(Some(&m), None, Some(&engine()), Some(3), false)["status"],
            "mismatch"
        );
        assert_eq!(
            registrations(Some(&m), None, Some(&engine()), Some(0), true)["status"],
            "mismatch"
        );
        assert_eq!(
            registrations(Some(&m), None, None, None, false)["status"],
            "inconclusive"
        );
        assert_eq!(registrations(None, None, None, None, false)["status"], "unknown");
    }

    fn snap(now_ms: i64, written_ms: i64, generation: Value) -> GuestIdentity {
        GuestIdentity {
            boot_id: Some("b".into()),
            manifest: GuestFile::Unknown,
            montero_log: None,
            maps_montero: None,
            collector_installed: true,
            snapshot: Some(json!({
                "v": 1, "now_mono_ns": now_ms * 1_000_000, "error": null,
                "state": {
                    "v": 1,
                    "collector": { "pid": 300, "boot_id": "b", "started_mono_ns": 0, "written_mono_ns": written_ms * 1_000_000 },
                    "received": 10, "generations": 1, "rejected": {},
                    "generation": generation,
                },
            })),
            collector_unit: Some(json!({ "ActiveState": "active", "MainPID": "300" })),
            engine_check: None,
        }
    }

    fn generation(pid: i64, start: u64, seq: i64, last_rx_ms: i64) -> Value {
        json!({
            "pid": pid, "start_ticks": start, "gen": "g1", "first_seq": 1, "last_seq": seq,
            "first_rx_mono_ns": 0, "last_rx_mono_ns": last_rx_ms * 1_000_000,
            "accepted": seq, "gaps": 0, "missed": 0,
            "init": { "root": 1, "window": 1, "visible": 1, "planck": 1, "decks": 4 },
        })
    }

    #[test]
    fn probe_states() {
        let m = manifest(true, "effective");
        let e = engine();
        let stale = DEFAULT_STALE_AFTER;
        let fresh = snap(10_000, 9_900, generation(420, 900, 20, 9_800));
        let r = evaluate_probe(Some(&m), &fresh, Some(&e), None, stale, None);
        assert_eq!(r.ui_responsiveness.0, "ok");
        assert_eq!(r.initialization.0, "ok");
        assert_eq!(r.collector.0, "ok");
        // Advancing across a window, and not.
        let earlier = snap(8_000, 7_900, generation(420, 900, 16, 7_800));
        let r = evaluate_probe(Some(&m), &fresh, Some(&e), Some(&earlier), stale, None);
        assert_eq!(r.ui_responsiveness.1["advanced_by"], 4);
        let same = snap(8_000, 7_900, generation(420, 900, 20, 7_800));
        assert_eq!(
            evaluate_probe(Some(&m), &fresh, Some(&e), Some(&same), stale, None)
                .ui_responsiveness
                .0,
            "stale"
        );
        // Old sample and the collector last wrote before it went stale: not
        // yet the UI's, as the collector may have just stopped.
        // The same sequence across the window, the collector having written
        // only just after the earlier look.
        let early = snap(8_000, 7_900, generation(420, 900, 20, 7_800));
        let late = snap(10_000, 8_100, generation(420, 900, 20, 7_800));
        let r = evaluate_probe(Some(&m), &late, Some(&e), Some(&early), stale, None);
        assert_eq!(r.ui_responsiveness.1["reason"], "collector_unconfirmed");
        let froze = snap(10_000, 9_300, generation(420, 900, 20, 8_800));
        let r = evaluate_probe(Some(&m), &froze, Some(&e), None, Duration::from_secs(1), None);
        assert_eq!(r.ui_responsiveness.1["reason"], "collector_unconfirmed");
        // Old sample, collector still writing: the UI is stale.
        let old = snap(10_000, 9_900, generation(420, 900, 20, 5_000));
        let r = evaluate_probe(Some(&m), &old, Some(&e), None, stale, None);
        assert_eq!((r.ui_responsiveness.0, r.initialization.0), ("stale", "stale"));
        // The collector stopped writing: never reported as a stale UI.
        let stalled = snap(10_000, 5_000, generation(420, 900, 20, 5_000));
        let r = evaluate_probe(Some(&m), &stalled, Some(&e), None, stale, None);
        assert_eq!(r.ui_responsiveness.0, "unavailable");
        assert_eq!(r.ui_responsiveness.1["reason"], "collector_stalled");
        // The collector stopped and removed its state.
        let mut stopped = snap(10_000, 9_900, Value::Null);
        stopped.snapshot = Some(json!({ "v": 1, "now_mono_ns": 1, "error": "missing", "state": null }));
        let r = evaluate_probe(Some(&m), &stopped, Some(&e), None, stale, None);
        assert_eq!(r.ui_responsiveness.1["reason"], "collector_stopped");
        assert_eq!(r.collector.0, "unavailable");
        // Another collector process than the unit's.
        let mut other = fresh.clone();
        other.collector_unit = Some(json!({ "ActiveState": "active", "MainPID": "301" }));
        assert_eq!(
            evaluate_probe(Some(&m), &other, Some(&e), None, stale, None)
                .ui_responsiveness
                .1["reason"],
            "collector_stalled"
        );
        // Nothing yet, and samples from an Engine that has since restarted.
        let none = snap(10_000, 9_900, Value::Null);
        assert_eq!(
            evaluate_probe(Some(&m), &none, Some(&e), None, stale, None)
                .ui_responsiveness
                .0,
            "awaiting_first_sample"
        );
        let restarted = GuestProc {
            start_ticks: 1500,
            ..e.clone()
        };
        let r = evaluate_probe(Some(&m), &fresh, Some(&restarted), None, stale, None);
        assert_eq!(r.ui_responsiveness.0, "awaiting_first_sample");
        assert_eq!(r.ui_responsiveness.1["discarded"]["start_ticks"], 900);
        // Initialization missing an object.
        let mut g = generation(420, 900, 20, 9_800);
        g["init"]["planck"] = json!(0);
        let r = evaluate_probe(Some(&m), &snap(10_000, 9_900, g), Some(&e), None, stale, None);
        assert_eq!((r.ui_responsiveness.0, r.initialization.0), ("ok", "failed"));
        assert_eq!(r.initialization.1["missing"][0], "planck");
        // The collector stopped writing between the two looks, within the
        // stall threshold of the second: the collector's state, not the UI's.
        let before = snap(8_000, 7_900, generation(420, 900, 20, 7_800));
        let after = snap(9_600, 7_900, generation(420, 900, 20, 7_800));
        let r = evaluate_probe(Some(&m), &after, Some(&e), Some(&before), stale, None);
        assert_eq!(r.ui_responsiveness.1["reason"], "collector_stalled");
        // Builds without the probe, and one with a collector it should not have.
        let cimin = manifest(false, "not_requested");
        let mut bare = fresh.clone();
        bare.collector_installed = false;
        let r = evaluate_probe(Some(&cimin), &bare, Some(&e), None, stale, None);
        assert_eq!((r.ui_responsiveness.0, r.collector.0), ("unsupported", "unsupported"));
        let r = evaluate_probe(Some(&cimin), &fresh, Some(&e), None, stale, None);
        assert_eq!((r.ui_responsiveness.0, r.collector.0), ("unsupported", "failed"));
        let off = manifest(false, "disabled");
        assert_eq!(
            evaluate_probe(Some(&off), &fresh, Some(&e), None, stale, None)
                .ui_responsiveness
                .0,
            "disabled"
        );
        assert_eq!(
            evaluate_probe(None, &fresh, Some(&e), None, stale, None)
                .ui_responsiveness
                .0,
            "unsupported"
        );
        let mut gone = fresh.clone();
        gone.collector_installed = false;
        assert_eq!(
            evaluate_probe(Some(&m), &gone, Some(&e), None, stale, None)
                .ui_responsiveness
                .1["reason"],
            "collector_missing"
        );
    }

    #[test]
    fn guest_output() {
        let m = serde_json::to_vec_pretty(&manifest(true, "effective")).unwrap();
        let text = format!(
            "boot_id=b\nmanifest_begin\n{}\n\nmanifest_end\nmontero_log=present\nmontero_line=montero: registered /x.rcc pid=1 start=2 sha256=aa\n\
             collector=installed\nsnapshot={{\"v\":1,\"now_mono_ns\":5,\"error\":null,\"state\":null}}\n\
             collector_unit=ActiveState=active SubState=running MainPID=300 NRestarts=0 \nmaps_montero=5\n",
            String::from_utf8_lossy(&m)
        );
        let g = parse_guest(&text);
        assert_eq!(g.boot_id.as_deref(), Some("b"));
        assert_eq!(g.manifest, GuestFile::Present(m));
        assert_eq!(g.montero_log.as_ref().map(Vec::len), Some(1));
        assert_eq!(g.maps_montero, Some(5));
        assert_eq!(g.snapshot.as_ref().unwrap()["now_mono_ns"], 5);
        assert_eq!(g.collector_unit.as_ref().unwrap()["MainPID"], "300");
        let g = parse_guest("boot_id=b\nmanifest=missing\nmontero_log=missing\ncollector=absent\n");
        assert_eq!(g.manifest, GuestFile::Missing);
        assert!(g.montero_log.is_none());
        assert!(!g.collector_installed);
    }

    #[test]
    fn samples_after_a_restore() {
        let (m, e) = (manifest(true, "effective"), engine());
        // Resumed at 9 s on the collector's clock, after sample 20 of g1.
        let from = Resumed {
            uptime_ns: 9_000_000_000,
            seq: Some(20),
            generation: json!("g1"),
            channel: "originsess".into(),
        };
        let of = |last_seq, last_rx_ms| {
            let s = snap(10_000, 9_900, generation(420, 900, last_seq, last_rx_ms));
            evaluate_probe(Some(&m), &s, Some(&e), None, DEFAULT_STALE_AFTER, Some(&from))
        };
        let r = of(20, 8_990);
        assert_eq!(r.ui_responsiveness.0, "awaiting_first_sample");
        assert_eq!(r.initialization.0, "awaiting_first_sample");
        assert_eq!(r.ui_responsiveness.1["discarded"]["last_seq"], 20);
        assert_eq!(r.collector.1["expected_session"], "originsess");
        // The channel it listens on is the snapshot's, or it hears nobody.
        for (channel, status) in [
            ("@montero/originsess/qengine/health", "ok"),
            ("@montero/qengine/health", "ok"),
            ("@montero/another/qengine/health", "failed"),
        ] {
            let mut s = snap(10_000, 9_900, generation(420, 900, 21, 9_500));
            s.snapshot.as_mut().unwrap()["state"]["collector"]["channel"] = json!(channel);
            let r = evaluate_probe(Some(&m), &s, Some(&e), None, DEFAULT_STALE_AFTER, Some(&from));
            assert_eq!(r.collector.0, status, "{channel}: {}", r.collector.1);
        }
        // A time after it with the baseline's sequence is not a new sample, nor
        // is a new sequence from before it.
        assert_eq!(of(20, 9_500).ui_responsiveness.0, "awaiting_first_sample");
        assert_eq!(of(21, 9_000).ui_responsiveness.0, "awaiting_first_sample");
        let r = of(21, 9_500);
        assert_eq!((r.ui_responsiveness.0, r.initialization.0), ("ok", "ok"));
        // A new generation counts from one again.
        let mut g = generation(420, 900, 1, 9_500);
        g["gen"] = json!("g2");
        let r = evaluate_probe(
            Some(&m),
            &snap(10_000, 9_900, g),
            Some(&e),
            None,
            DEFAULT_STALE_AFTER,
            Some(&from),
        );
        assert_eq!(r.ui_responsiveness.0, "ok");
    }
}
