//! Application health per session, and waits on guest conditions.
//!
//! Each observation carries its source, status and age, so a caller can tell a
//! fresh failure from a stale success and a probe that cannot run here from one
//! that ran and failed. The stable-application check samples the family's unit
//! over a window and passes only if every sample saw the unit active and
//! running, zero restarts and the same live application in the unit's cgroup:
//! same PID, same start time, same boot. The unit and the executables come from
//! the registry (guest.rs). On Engine the unit's MainPID is the launcher shell,
//! which outlives Engine across a soft reset, so it alone never passes, and an
//! older MPC's is systemd-inhibit. A stable process proves neither a responsive
//! UI nor playback.
//!
//! `app_process` is that check for every family. `engine_process` is the same
//! one on Engine, as it was before there was another, and unsupported elsewhere,
//! as are the observations MONTERO makes.
//!
//! Where the build has MONTERO's health probe, UI responsiveness and
//! initialization come from it, through the guest's collector (identity.rs),
//! read at the start and the end of the window. The same look checks the
//! guest's manifest against the instance's and the mods the live Engine
//! registered against the manifest.

use crate::collect;
use crate::error::{Error, Result, Status};
use crate::guest::{self, GuestApp, GuestProc, SshTarget, UnitProbe};
use crate::identity;
use crate::instance::Repo;
use crate::qmp::Qmp;
use crate::session::{self, Record, SessionState};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct Observation {
    pub name: &'static str,
    pub source: &'static str,
    /// ok, failed, unavailable (could not be observed now), unsupported (no
    /// probe for it here) or not_observed (another command observes it).
    pub status: &'static str,
    /// Milliseconds since it was observed, when the report was made.
    pub age_ms: Option<u128>,
    pub detail: Value,
    #[serde(skip)]
    at: Option<Instant>,
}

fn obs(
    name: &'static str,
    source: &'static str,
    status: &'static str,
    at: Option<Instant>,
    detail: Value,
) -> Observation {
    Observation {
        name,
        source,
        status,
        age_ms: None,
        detail,
        at,
    }
}

#[derive(Debug, Serialize)]
pub struct Sample {
    pub t_ms: u128,
    pub ok: bool,
    pub boot_id: Option<String>,
    pub active_state: Option<String>,
    pub sub_state: Option<String>,
    pub n_restarts: Option<u32>,
    pub main_pid: Option<i32>,
    /// The application, serialized as `engine` in engine_process.
    pub app: Option<GuestProc>,
    pub error: Option<String>,
}

pub struct HealthRequest<'a> {
    /// None for whichever unit runs the application in this guest.
    pub unit: Option<&'a str>,
    pub observe: Duration,
    pub interval: Duration,
    /// The application, whatever the family.
    pub require_stable_app: bool,
    /// The same on Engine, refused elsewhere.
    pub require_stable_engine: bool,
    /// How old the probe's last sample may be before the UI is stale.
    pub stale_after: Duration,
    /// Observations that must be ok, by name, or the request fails.
    pub require: Vec<String>,
}

/// Every observation health reports, the names --require takes.
pub const OBSERVATIONS: &[&str] = &[
    "vm",
    "guest_access",
    "app_process",
    "engine_process",
    "quit_history",
    "build_identity",
    "mods",
    "health_collector",
    "visible_ui",
    "ui_responsiveness",
    "initialization",
    "deck_activity",
    "audio_output",
];

/// Why a window of samples is not a stable application, or nothing if it is.
/// `name` is what the reasons call it: Engine, MPC, MPC Sample.
pub fn stability_problems(samples: &[Sample], observe: Duration, interval: Duration, name: &str) -> Vec<String> {
    let mut why = Vec::new();
    let Some(first) = samples.first() else {
        return vec!["no samples".into()];
    };
    let identity = first.app.clone();
    if identity.is_none() {
        why.push(format!("no {name} process in the unit's cgroup"));
    }
    let mut prev = 0u128;
    // An interval, plus the time a probe may take.
    let max_gap = interval.as_millis() + 5000;
    for s in samples {
        if !s.ok {
            why.push(format!(
                "observation lost at {} ms: {}",
                s.t_ms,
                s.error.as_deref().unwrap_or("no answer")
            ));
            continue;
        }
        if s.t_ms - prev > max_gap {
            why.push(format!("no observation between {prev} ms and {} ms", s.t_ms));
        }
        prev = s.t_ms;
        if s.active_state.as_deref() != Some("active") || s.sub_state.as_deref() != Some("running") {
            why.push(format!(
                "unit {}/{} at {} ms",
                s.active_state.as_deref().unwrap_or("?"),
                s.sub_state.as_deref().unwrap_or("?"),
                s.t_ms
            ));
        }
        if s.n_restarts != Some(0) {
            why.push(format!(
                "{} restarts at {} ms",
                s.n_restarts.map_or("unknown".to_string(), |n| n.to_string()),
                s.t_ms
            ));
        }
        if s.boot_id != first.boot_id {
            why.push(format!("the guest rebooted by {} ms", s.t_ms));
        }
        if identity.is_some() && s.app != identity {
            why.push(match &s.app {
                None => format!("{name} gone at {} ms", s.t_ms),
                Some(e) => format!("{name} replaced by pid {} at {} ms", e.pid, s.t_ms),
            });
        }
    }
    let last = samples.iter().rev().find(|s| s.ok).map_or(0, |s| s.t_ms);
    if last < observe.as_millis() {
        why.push(format!(
            "observations stop at {last} ms of a {} ms window",
            observe.as_millis()
        ));
    }
    why.dedup();
    why
}

/// What one look at the guest gave: the unit's probe, or the boot alone where
/// there is no unit to look at.
enum Look {
    Unit(UnitProbe),
    Boot(String),
}

impl Look {
    fn unit(&self) -> Option<&UnitProbe> {
        match self {
            Look::Unit(p) => Some(p),
            Look::Boot(_) => None,
        }
    }

    fn boot_id(&self) -> &str {
        match self {
            Look::Unit(p) => &p.boot_id,
            Look::Boot(b) => b,
        }
    }
}

fn app_of(p: &UnitProbe, app: &GuestApp) -> Option<GuestProc> {
    app.application.as_ref().and_then(|a| p.app(a)).cloned()
}

fn sample_of(t_ms: u128, look: &Result<Look>, app: &GuestApp) -> Sample {
    let p = look.as_ref().ok().and_then(Look::unit);
    Sample {
        t_ms,
        ok: look.is_ok(),
        boot_id: look.as_ref().ok().map(|l| l.boot_id().to_string()),
        active_state: p.map(|p| p.active_state.clone()),
        sub_state: p.map(|p| p.sub_state.clone()),
        n_restarts: p.and_then(|p| p.n_restarts),
        main_pid: p.and_then(|p| p.main_pid),
        app: p.and_then(|p| app_of(p, app)),
        error: look.as_ref().err().map(|e| format!("{}: {}", e.code, e.message)),
    }
}

/// The samples as engine_process has always had them, with `engine` for `app`.
fn engine_samples(samples: &[Sample]) -> Value {
    let mut v = serde_json::to_value(samples).unwrap_or_default();
    for s in v.as_array_mut().into_iter().flatten() {
        if let Some(o) = s.as_object_mut()
            && let Some(p) = o.remove("app")
        {
            o.insert("engine".into(), p);
        }
    }
    v
}

fn vm_observation(r: &Record) -> Observation {
    let at = Instant::now();
    match Qmp::connect(&r.paths.qmp, Duration::from_secs(2)).and_then(|mut q| q.execute("query-status", None)) {
        Ok(s) => {
            let running = s["status"] == "running";
            obs("vm", "qmp", if running { "ok" } else { "failed" }, Some(at), s)
        }
        Err(e) => obs(
            "vm",
            "qmp",
            "unavailable",
            Some(at),
            json!({ "error": e.code, "message": e.message }),
        ),
    }
}

/// Health of a running session, observed over a window.
pub fn health(repo: &Repo, id: &str, req: HealthRequest) -> Result<Value> {
    if let Some(bad) = req.require.iter().find(|n| !OBSERVATIONS.contains(&n.as_str())) {
        return Err(Error::invalid(
            "unknown_observation",
            format!("--require takes {} (got '{bad}')", OBSERVATIONS.join(", ")),
        ));
    }
    let r = session::find(repo, id)?;
    guest::running(&r)?;
    let app = GuestApp::of(repo, &r)?;
    if req.require_stable_engine {
        app.require_engine("--require-stable-engine", "--require-stable-app")?;
    }
    if req.require_stable_app {
        app.require()?;
    }
    let target = SshTarget::from_record(&r)?;
    // None for a family with nothing recorded, never another family's unit.
    let unit = match (req.unit, &app.application) {
        (Some(u), _) => Some(u.to_string()),
        (None, Some(a)) => guest::app_unit(&r, &target, a, Instant::now() + Duration::from_secs(10))
            .or_else(|| a.units.first().cloned()),
        (None, None) => None,
    };
    if let Some(u) = &unit {
        guest::check_unit(u)?;
    }
    let unit = unit.as_deref();
    let mut observations = Vec::new();

    // The probe's collector, once before the window and once after it, so
    // the heartbeat has to advance across it.
    let early = app
        .is_engine()
        .then(|| identity::probe(&r, &target, None, Instant::now() + Duration::from_secs(10)).ok())
        .flatten();
    let started = Instant::now();
    let window_end = started + req.observe;
    let mut samples = Vec::new();
    // Every interval from the start, and once more at the end of the window,
    // so the last sample is never short of it.
    let (probe_at, probe) = loop {
        let t = Instant::now();
        let until = t + Duration::from_secs(5);
        let p = match unit {
            Some(u) => guest::unit_probe(&r, &target, u, &app, until).map(Look::Unit),
            None => guest::boot_probe(&r, &target, until).map(Look::Boot),
        };
        samples.push(sample_of(t.duration_since(started).as_millis(), &p, &app));
        if t >= window_end {
            break (t, p);
        }
        std::thread::sleep(
            (t + req.interval)
                .min(window_end)
                .saturating_duration_since(Instant::now()),
        );
    };
    observations.push(vm_observation(&r));
    let access_ok = samples.iter().all(|s| s.ok);
    observations.push(obs(
        "guest_access",
        "ssh",
        if access_ok {
            "ok"
        } else if samples.iter().any(|s| s.ok) {
            "failed"
        } else {
            "unavailable"
        },
        Some(probe_at),
        json!({ "samples": samples.len(), "failed": samples.iter().filter(|s| !s.ok).count() }),
    ));
    // Quit history for this boot, from what systemd and Engine's launcher
    // logged.
    let qat = Instant::now();
    let r = session::find(repo, id).unwrap_or(r);
    let q = unit.map(|u| {
        guest::run(
            &r,
            &target,
            &format!("journalctl -b 0 -u {} -o json --no-pager", guest::shell_quote(u)),
            qat + Duration::from_secs(10),
            16 << 20,
        )
    });
    let mut starts = None;
    let quit_obs = match q {
        None => obs(
            "quit_history",
            "journal",
            "unsupported",
            None,
            json!({ "reason": app.unknown_reason() }),
        ),
        Some(Ok(o)) if o.exit_code == 0 => {
            let mut lines = o.stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
            let events = collect::quit_events(&r, unit.unwrap_or_default(), app.is_engine(), &mut lines);
            starts = Some(events.iter().filter(|e| e.kind == "unit_started").count());
            let exits = events
                .iter()
                .filter(|e| {
                    matches!(
                        e.kind,
                        "quit_reason" | "crash" | "exit_code" | "clean_exit" | "main_exited" | "main_killed"
                    )
                })
                .count();
            obs(
                "quit_history",
                "journal",
                if exits == 0 { "ok" } else { "failed" },
                Some(qat),
                json!({ "boot": "current", "exits": exits, "events": events }),
            )
        }
        Some(Ok(o)) => obs(
            "quit_history",
            "journal",
            "unavailable",
            Some(qat),
            json!({ "exit_code": o.exit_code, "stderr": o.stderr }),
        ),
        Some(Err(e)) => obs(
            "quit_history",
            "journal",
            "unavailable",
            Some(qat),
            json!({ "error": e.code, "message": e.message }),
        ),
    };
    // systemd before 235 (Prime 4 1.3.3 ships 234) has no NRestarts. The
    // unit's starts in this boot's journal, less the first, stand in for it,
    // counted from PID 1's own lines about the unit: Engine's output on that
    // firmware is too much to read through in time under TCG.
    let mut restarts_source = "systemd";
    let no_nrestarts = samples.iter().filter(|s| s.ok).all(|s| s.n_restarts.is_none());
    if no_nrestarts && let Some(u) = unit {
        let cmd = format!(
            "journalctl -b 0 _PID=1 UNIT={} -o cat --no-pager",
            guest::shell_quote(u)
        );
        starts = guest::run(&r, &target, &cmd, Instant::now() + Duration::from_secs(10), 1 << 20)
            .ok()
            .filter(|o| o.exit_code == 0)
            .map(|o| o.stdout.lines().filter(|l| l.starts_with("Started ")).count())
            .or(starts);
    }
    // No start at all is a journal that lost them, not a unit that never
    // restarted: the count stays unknown, which is not stable.
    if no_nrestarts && let Some(n) = starts.and_then(|n| n.checked_sub(1)) {
        restarts_source = "journal";
        for s in samples.iter_mut().filter(|s| s.ok) {
            s.n_restarts = Some(n as u32);
        }
    }
    // Whether it was stable, None for a family whose application is unknown.
    let name = app.application.as_ref().map(|a| a.name());
    let problems = name
        .as_ref()
        .map(|n| stability_problems(&samples, req.observe, req.interval, n));
    let stable = problems.as_ref().map(|p| p.is_empty());
    let detail = |samples: Value| {
        json!({
            "unit": unit,
            "stable": stable,
            "problems": problems.clone().unwrap_or_default(),
            "identity": samples_identity(&samples),
            "main_pid": samples[0]["main_pid"],
            "restarts_source": restarts_source,
            "window_ms": req.observe.as_millis(),
            "interval_ms": req.interval.as_millis(),
            "last": probe.as_ref().ok().and_then(Look::unit),
            "samples": samples,
        })
    };
    let process_status = match (&probe, stable) {
        (_, None) => "unsupported",
        (Err(_), _) => "unavailable",
        (Ok(_), Some(true)) => "ok",
        (Ok(_), Some(false)) => "failed",
    };
    let mut d = detail(serde_json::to_value(&samples).unwrap_or_default());
    d["name"] = json!(name);
    d["family"] = json!(app.family);
    d["executables"] = json!(app.application.as_ref().map(|a| &a.executables));
    if stable.is_none() {
        d["reason"] = json!(app.unknown_reason());
    }
    observations.push(obs("app_process", "systemd_cgroup", process_status, Some(probe_at), d));
    observations.push(if app.is_engine() {
        obs(
            "engine_process",
            "systemd_cgroup",
            process_status,
            Some(probe_at),
            detail(engine_samples(&samples)),
        )
    } else {
        obs(
            "engine_process",
            "systemd_cgroup",
            "unsupported",
            None,
            json!({ "reason": format!("{} does not run Engine; app_process is its application", app.family) }),
        )
    });

    observations.push(quit_obs);

    // Identity, registrations and the probe, from one look at the guest after
    // the window, against the live application the last sample saw.
    let iat = Instant::now();
    let live = probe.as_ref().ok().and_then(Look::unit).and_then(|p| app_of(p, &app));
    let manifest_read = identity::session_manifest(&r);
    let manifest = identity::manifest_of(&manifest_read);
    let session_build = r.identity["instance_build"]["build_id"].as_str();
    let late = identity::probe(&r, &target, live.as_ref().map(|e| e.pid), iat + Duration::from_secs(10));
    let mut last_check = json!(null);
    match &late {
        Ok(g) => {
            // The process the last sample saw may have gone since; a heartbeat
            // the collector still holds from it is not this moment's.
            let probe_boot = probe.as_ref().map(|p| p.boot_id().to_string()).unwrap_or_default();
            let live = live.clone().filter(|e| g.engine_still(e, &probe_boot));
            let check = identity::manifest_check(&manifest_read, &g.manifest, session_build);
            let status = match check["status"].as_str() {
                Some("match") => "ok",
                Some("instance_unknown" | "unknown") => "unsupported",
                _ => "failed",
            };
            observations.push(obs(
                "build_identity",
                "guest_manifest",
                status,
                Some(iat),
                check.clone(),
            ));
            let regs = if app.is_engine() {
                identity::registrations(
                    manifest,
                    g.montero_log.as_deref(),
                    live.as_ref(),
                    g.maps_montero,
                    g.collector_installed,
                )
            } else {
                identity::not_engine(&app.family)
            };
            let status = match regs["status"].as_str() {
                Some("verified" | "uninstrumented") => "ok",
                Some("mismatch") => "failed",
                Some("inconclusive") => "unavailable",
                _ => "unsupported",
            };
            // Nothing was observed of what the family cannot have.
            let at = app.is_engine().then_some(iat);
            observations.push(obs("mods", "montero_log", status, at, regs.clone()));
            let p = if app.is_engine() {
                identity::evaluate_probe(manifest, g, live.as_ref(), early.as_ref(), req.stale_after)
            } else {
                identity::ProbeReport::not_engine(&app.family)
            };
            observations.push(obs(
                "health_collector",
                "collector",
                p.collector.0,
                at,
                p.collector.1.clone(),
            ));
            observations.push(obs(
                "ui_responsiveness",
                "montero_probe",
                p.ui_responsiveness.0,
                at,
                p.ui_responsiveness.1.clone(),
            ));
            observations.push(obs(
                "initialization",
                "montero_probe",
                p.initialization.0,
                at,
                p.initialization.1.clone(),
            ));
            last_check = json!({
                "at": session::now(),
                "boot_id": g.boot_id,
                "engine": live.as_ref().filter(|_| app.is_engine()).map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks })),
                "application": live.as_ref().map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks })),
                "manifest": check["status"],
                "guest_build_id": check["guest"]["build_id"],
                "mods": regs["status"],
                "loaded": regs["mods"],
                "collector": p.collector.0,
                "ui_responsiveness": p.ui_responsiveness.0,
            });
        }
        Err(e) => {
            let d = json!({ "error": e.code, "message": e.message });
            for (name, source) in [
                ("build_identity", "guest_manifest"),
                ("mods", "montero_log"),
                ("health_collector", "collector"),
                ("ui_responsiveness", "montero_probe"),
                ("initialization", "montero_probe"),
            ] {
                observations.push(if name == "build_identity" || app.is_engine() {
                    obs(name, source, "unavailable", Some(iat), d.clone())
                } else {
                    obs(name, source, "unsupported", None, identity::not_engine(&app.family))
                });
            }
        }
    }
    if !last_check.is_null() {
        let _ = session::update(&r.paths, |rec| {
            if rec.identity.is_object() {
                rec.identity["last_check"] = last_check.clone();
            }
        });
    }
    observations.push(obs(
        "visible_ui",
        "screenshot",
        "not_observed",
        None,
        json!({ "note": "take one with `qengine screenshot` and classify it" }),
    ));
    let deck_why = if !app.is_engine() {
        "only Engine has decks to report"
    } else if manifest.is_some_and(|m| m["build"]["profile"] == "ci") {
        "ci's device state probes are not built yet"
    } else {
        "needs ci's device state probes, which are not built yet"
    };
    for (name, why) in [
        ("deck_activity", deck_why),
        ("audio_output", "needs host audio capture"),
    ] {
        observations.push(obs(name, "none", "unsupported", None, json!({ "reason": why })));
    }
    let reported = Instant::now();
    for o in &mut observations {
        o.age_ms = o.at.map(|a| reported.duration_since(a).as_millis());
    }
    let mut unmet: Vec<String> = req
        .require
        .iter()
        .filter_map(|n| {
            let o = observations.iter().find(|o| o.name == n.as_str())?;
            (o.status != "ok").then(|| format!("{n} is {}", o.status))
        })
        .collect();
    // Nothing required is accepted from a guest known to be another build.
    if let Some(b) = observations.iter().find(|o| o.name == "build_identity")
        && (!req.require.is_empty() || req.require_stable_engine || req.require_stable_app)
        && b.status == "failed"
        && !req.require.iter().any(|n| n == "build_identity")
    {
        unmet.push(format!(
            "the guest is not the session's build ({}), so nothing required of it is accepted",
            b.detail["status"].as_str().unwrap_or("failed")
        ));
    }
    let report = json!({
        "session": r.id,
        "build_id": manifest.and_then(|m| m["build_id"].as_str()),
        "observations": observations,
        "family": app.family,
        "require_stable_app": req.require_stable_app,
        // Null where the family's application is not known.
        "stable_app": stable,
        "require_stable_engine": req.require_stable_engine,
        // Null where there is no Engine to be stable.
        "stable_engine": stable.filter(|_| app.is_engine()),
        "required": req.require,
        "unmet": unmet,
    });
    if (req.require_stable_engine || req.require_stable_app) && stable != Some(true) {
        return Err(Error::new(
            Status::GuestFailure,
            if req.require_stable_engine {
                "engine_unstable"
            } else {
                "app_unstable"
            },
            format!(
                "{} was not stable for the {} s window: {}",
                name.as_deref().unwrap_or("the application"),
                req.observe.as_secs(),
                problems.unwrap_or_default().join("; ")
            ),
        )
        .with_details(report));
    }
    if !unmet.is_empty() {
        return Err(Error::new(
            Status::GuestFailure,
            "requirement_unmet",
            format!("required observations were not ok: {}", unmet.join("; ")),
        )
        .with_details(report));
    }
    Ok(report)
}

/// The application the first sample saw, which every other must see again.
fn samples_identity(samples: &Value) -> Value {
    let first = &samples[0];
    first.get("app").or(first.get("engine")).cloned().unwrap_or(Value::Null)
}

#[derive(Debug, Clone)]
pub enum GuestUntil {
    Access,
    ServiceActive(String),
    /// The family's application. None for whichever unit runs it in this guest.
    AppRunning(Option<String>),
    /// The same on Engine, refused elsewhere.
    EngineRunning(Option<String>),
}

/// Wait for a guest condition. A timeout ends only the wait; the session is
/// left as it is.
pub fn wait(repo: &Repo, id: &str, until: &GuestUntil, timeout: Duration) -> Result<Value> {
    let started = Instant::now();
    let deadline = started + timeout;
    if let GuestUntil::ServiceActive(u) | GuestUntil::AppRunning(Some(u)) | GuestUntil::EngineRunning(Some(u)) = until {
        guest::check_unit(u)?;
    }
    let app = GuestApp::of(repo, &session::find(repo, id)?)?;
    match until {
        GuestUntil::AppRunning(_) => {
            app.require()?;
        }
        GuestUntil::EngineRunning(_) => {
            app.require_engine("engine-running", "app-running")?;
        }
        GuestUntil::Access | GuestUntil::ServiceActive(_) => {}
    }
    let mut resolved: Option<String> = None;
    let mut last: Value = Value::Null;
    loop {
        let r = session::find(repo, id)?;
        let eff = session::effective_state(&r);
        if eff.terminal() {
            return Err(Error::new(
                Status::GuestFailure,
                "session_ended",
                format!("session {id} ended ({eff:?}) while waiting"),
            )
            .with_details(json!({ "last": last })));
        }
        if eff == SessionState::Running {
            // Without prepared access there is nothing to wait on.
            let target = SshTarget::from_record(&r)?;
            let step = deadline.min(Instant::now() + Duration::from_secs(10));
            match until {
                GuestUntil::Access => {
                    match guest::run(&r, &target, "cat /proc/sys/kernel/random/boot_id", step, 4096) {
                        Ok(o) if o.exit_code == 0 => {
                            return Ok(
                                json!({ "boot_id": o.stdout.trim(), "elapsed_ms": started.elapsed().as_millis() }),
                            );
                        }
                        Ok(o) => last = json!({ "exit_code": o.exit_code, "stderr": o.stderr }),
                        Err(e) => last = json!({ "error": e.code, "message": e.message }),
                    }
                }
                GuestUntil::ServiceActive(u) => match guest::unit_probe(&r, &target, u, &app, step) {
                    Ok(p) if p.active() => {
                        return Ok(json!({ "probe": p, "elapsed_ms": started.elapsed().as_millis() }));
                    }
                    Ok(p) => last = serde_json::to_value(&p).unwrap_or_default(),
                    Err(e) => last = json!({ "error": e.code, "message": e.message }),
                },
                GuestUntil::AppRunning(unit) | GuestUntil::EngineRunning(unit) => {
                    let application = app.require()?;
                    let u = unit.clone().or_else(|| {
                        if resolved.is_none() {
                            resolved = guest::app_unit(&r, &target, application, step);
                        }
                        resolved.clone().or(application.units.first().cloned())
                    });
                    match guest::unit_probe(&r, &target, &u.unwrap_or_default(), &app, step) {
                        Ok(p) => {
                            if p.active()
                                && let Some(live) = p.app(application)
                            {
                                let mut v = json!({ "probe": p, "elapsed_ms": started.elapsed().as_millis() });
                                if matches!(until, GuestUntil::AppRunning(_)) {
                                    v["app"] = json!(live);
                                }
                                return Ok(v);
                            }
                            last = serde_json::to_value(&p).unwrap_or_default();
                        }
                        Err(e) => last = json!({ "error": e.code, "message": e.message }),
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            // MPC Sample's application takes the guest's network down as it
            // starts, and with it access prepared before that.
            let lost = !app.is_engine() && last["error"].is_string();
            return Err(Error::timeout(
                "wait_timeout",
                format!(
                    "session {id} did not reach the state in time; it continues{}",
                    if lost {
                        ", but its guest does not answer over SSH: run `qengine access prepare` again"
                    } else {
                        ""
                    }
                ),
            )
            .with_details(json!({ "state": eff, "last": last })));
        }
        std::thread::sleep(Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stability_problems(samples: &[Sample], observe: Duration, interval: Duration) -> Vec<String> {
        super::stability_problems(samples, observe, interval, "Engine")
    }

    fn s(t: u128, restarts: u32, engine: Option<(i32, u64)>) -> Sample {
        Sample {
            t_ms: t,
            ok: true,
            boot_id: Some("b".into()),
            active_state: Some("active".into()),
            sub_state: Some("running".into()),
            n_restarts: Some(restarts),
            main_pid: Some(400),
            app: engine.map(|(pid, st)| GuestProc {
                pid,
                start_ticks: st,
                exe: "/usr/Engine/Engine".into(),
            }),
            error: None,
        }
    }

    #[test]
    fn stability() {
        let (w, i) = (Duration::from_secs(3), Duration::from_secs(1));
        let good: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, Some((420, 9)))).collect();
        assert!(stability_problems(&good, w, i).is_empty());
        let mut replaced: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, Some((420, 9)))).collect();
        replaced[2].app = Some(GuestProc {
            pid: 420,
            start_ticks: 99,
            exe: "/usr/Engine/Engine".into(),
        });
        assert!(
            !stability_problems(&replaced, w, i).is_empty(),
            "a restarted Engine with a reused PID"
        );
        let wrapper_only: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, None)).collect();
        assert!(!stability_problems(&wrapper_only, w, i).is_empty());
        let restarted: Vec<Sample> = (0..4).map(|n| s(n * 1000, 1, Some((420, 9)))).collect();
        assert!(!stability_problems(&restarted, w, i).is_empty());
        let mut lost: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, Some((420, 9)))).collect();
        lost[1].ok = false;
        assert!(!stability_problems(&lost, w, i).is_empty());
        let short = vec![s(0, 0, Some((420, 9)))];
        assert!(!stability_problems(&short, Duration::from_secs(10), i).is_empty());
        // One sample at the start and one at the end, for a long interval.
        let wide = vec![s(0, 0, Some((420, 9))), s(3000, 0, Some((420, 9)))];
        assert!(stability_problems(&wide, w, Duration::from_secs(15)).is_empty());
        assert!(!stability_problems(&wide[..1], w, Duration::from_secs(15)).is_empty());
        // The reasons name the application, and say Engine only of Engine.
        let named = |s: &[Sample]| super::stability_problems(s, w, i, "MPC Sample").join("; ");
        assert!(named(&replaced).contains("MPC Sample replaced by pid 420 at 2000 ms"));
        assert!(named(&wrapper_only).contains("no MPC Sample process in the unit's cgroup"));
        let gone: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, (n < 2).then_some((420, 9)))).collect();
        assert!(named(&gone).contains("MPC Sample gone at 2000 ms"));
        assert!(!named(&gone).contains("Engine"));
    }
}
