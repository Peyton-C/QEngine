//! Application health per session, and waits on guest conditions.
//!
//! Each observation carries its source, status and age, so a caller can tell a
//! fresh failure from a stale success and a probe that cannot run here from one
//! that ran and failed. The stable-Engine check samples engine.service over a
//! window and passes only if every sample saw the unit active and running,
//! zero restarts and the same live /usr/Engine/Engine in the unit's cgroup:
//! same PID, same start time, same boot. The unit's MainPID is the launcher
//! shell, which outlives Engine across a soft reset, so it alone never passes.
//! A stable process proves neither a responsive UI nor playback.
//!
//! Where the build has MONTERO's health probe, UI responsiveness and
//! initialization come from it, through the guest's collector (identity.rs),
//! read at the start and the end of the window. The same look checks the
//! guest's manifest against the instance's and the mods the live Engine
//! registered against the manifest.

use crate::collect;
use crate::error::{Error, Result, Status};
use crate::guest::{self, GuestProc, SshTarget, UnitProbe};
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
    pub engine: Option<GuestProc>,
    pub error: Option<String>,
}

pub struct HealthRequest<'a> {
    /// None for whichever unit runs Engine in this guest.
    pub unit: Option<&'a str>,
    pub observe: Duration,
    pub interval: Duration,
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

/// Why a window of samples is not a stable Engine, or nothing if it is.
pub fn stability_problems(samples: &[Sample], observe: Duration, interval: Duration) -> Vec<String> {
    let mut why = Vec::new();
    let Some(first) = samples.first() else {
        return vec!["no samples".into()];
    };
    let identity = first.engine.clone();
    if identity.is_none() {
        why.push("no Engine process in the unit's cgroup".into());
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
        if identity.is_some() && s.engine != identity {
            why.push(match &s.engine {
                None => format!("Engine gone at {} ms", s.t_ms),
                Some(e) => format!("Engine replaced by pid {} at {} ms", e.pid, s.t_ms),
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

fn sample_of(t_ms: u128, p: &Result<UnitProbe>) -> Sample {
    match p {
        Ok(p) => Sample {
            t_ms,
            ok: true,
            boot_id: Some(p.boot_id.clone()),
            active_state: Some(p.active_state.clone()),
            sub_state: Some(p.sub_state.clone()),
            n_restarts: p.n_restarts,
            main_pid: p.main_pid,
            engine: p.engine().cloned(),
            error: None,
        },
        Err(e) => Sample {
            t_ms,
            ok: false,
            boot_id: None,
            active_state: None,
            sub_state: None,
            n_restarts: None,
            main_pid: None,
            engine: None,
            error: Some(format!("{}: {}", e.code, e.message)),
        },
    }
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
    let target = SshTarget::from_record(&r)?;
    let unit = match req.unit {
        Some(u) => u.to_string(),
        None => guest::engine_unit(&r, &target, Instant::now() + Duration::from_secs(10))
            .unwrap_or_else(|| guest::ENGINE_UNITS[0].to_string()),
    };
    guest::check_unit(&unit)?;
    let unit = unit.as_str();
    let mut observations = Vec::new();

    // The probe's collector, once before the window and once after it, so
    // the heartbeat has to advance across it.
    let early = identity::probe(&r, &target, None, Instant::now() + Duration::from_secs(10)).ok();
    let started = Instant::now();
    let window_end = started + req.observe;
    let mut samples = Vec::new();
    // Every interval from the start, and once more at the end of the window,
    // so the last sample is never short of it.
    let (probe_at, probe) = loop {
        let t = Instant::now();
        let p = guest::unit_probe(&r, &target, unit, t + Duration::from_secs(5));
        samples.push(sample_of(t.duration_since(started).as_millis(), &p));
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
    // Quit history for this boot, from what the launcher and systemd logged.
    let qat = Instant::now();
    let r = session::find(repo, id).unwrap_or(r);
    let q = guest::run(
        &r,
        &target,
        &format!("journalctl -b 0 -u {} -o json --no-pager", guest::shell_quote(unit)),
        qat + Duration::from_secs(10),
        16 << 20,
    );
    let mut starts = None;
    let quit_obs = match q {
        Ok(o) if o.exit_code == 0 => {
            let mut lines = o.stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
            let events = collect::quit_events(&r, unit, &mut lines);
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
        Ok(o) => obs(
            "quit_history",
            "journal",
            "unavailable",
            Some(qat),
            json!({ "exit_code": o.exit_code, "stderr": o.stderr }),
        ),
        Err(e) => obs(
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
    if no_nrestarts {
        let cmd = format!(
            "journalctl -b 0 _PID=1 UNIT={} -o cat --no-pager",
            guest::shell_quote(unit)
        );
        starts = guest::run(&r, &target, &cmd, Instant::now() + Duration::from_secs(10), 1 << 20)
            .ok()
            .filter(|o| o.exit_code == 0)
            .map(|o| o.stdout.lines().filter(|l| l.starts_with("Started ")).count())
            .or(starts);
    }
    if no_nrestarts && let Some(n) = starts {
        restarts_source = "journal";
        for s in samples.iter_mut().filter(|s| s.ok) {
            s.n_restarts = Some(n.saturating_sub(1) as u32);
        }
    }
    let problems = stability_problems(&samples, req.observe, req.interval);
    let stable = problems.is_empty();
    let engine_detail = json!({
        "unit": unit,
        "stable": stable,
        "problems": problems,
        "identity": samples.first().and_then(|s| s.engine.clone()),
        "main_pid": samples.first().and_then(|s| s.main_pid),
        "restarts_source": restarts_source,
        "window_ms": req.observe.as_millis(),
        "interval_ms": req.interval.as_millis(),
        "last": probe.as_ref().ok(),
        "samples": samples,
    });
    observations.push(obs(
        "engine_process",
        "systemd_cgroup",
        match (&probe, stable) {
            (Err(_), _) => "unavailable",
            (Ok(_), true) => "ok",
            (Ok(_), false) => "failed",
        },
        Some(probe_at),
        engine_detail,
    ));

    observations.push(quit_obs);

    // Identity, registrations and the probe, from one look at the guest after
    // the window, against the live Engine the last sample saw.
    let iat = Instant::now();
    let live = probe.as_ref().ok().and_then(|p| p.engine().cloned());
    let manifest_read = identity::session_manifest(&r);
    let manifest = identity::manifest_of(&manifest_read);
    let session_build = r.identity["instance_build"]["build_id"].as_str();
    let late = identity::probe(&r, &target, live.as_ref().map(|e| e.pid), iat + Duration::from_secs(10));
    let mut last_check = json!(null);
    match &late {
        Ok(g) => {
            // The Engine the last sample saw may have gone since; a heartbeat
            // the collector still holds from it is not this moment's.
            let probe_boot = probe.as_ref().map(|p| p.boot_id.clone()).unwrap_or_default();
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
            let regs = identity::registrations(
                manifest,
                g.montero_log.as_deref(),
                live.as_ref(),
                g.maps_montero,
                g.collector_installed,
            );
            let status = match regs["status"].as_str() {
                Some("verified" | "uninstrumented") => "ok",
                Some("mismatch") => "failed",
                Some("inconclusive") => "unavailable",
                _ => "unsupported",
            };
            observations.push(obs("mods", "montero_log", status, Some(iat), regs.clone()));
            let p = identity::evaluate_probe(manifest, g, live.as_ref(), early.as_ref(), req.stale_after);
            observations.push(obs(
                "health_collector",
                "collector",
                p.collector.0,
                Some(iat),
                p.collector.1.clone(),
            ));
            observations.push(obs(
                "ui_responsiveness",
                "montero_probe",
                p.ui_responsiveness.0,
                Some(iat),
                p.ui_responsiveness.1.clone(),
            ));
            observations.push(obs(
                "initialization",
                "montero_probe",
                p.initialization.0,
                Some(iat),
                p.initialization.1.clone(),
            ));
            last_check = json!({
                "at": session::now(),
                "boot_id": g.boot_id,
                "engine": live.as_ref().map(|e| json!({ "pid": e.pid, "start_ticks": e.start_ticks })),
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
                observations.push(obs(name, source, "unavailable", Some(iat), d.clone()));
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
    let deck_why = if manifest.is_some_and(|m| m["build"]["profile"] == "ci") {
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
        && (!req.require.is_empty() || req.require_stable_engine)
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
        "require_stable_engine": req.require_stable_engine,
        "stable_engine": stable,
        "required": req.require,
        "unmet": unmet,
    });
    if req.require_stable_engine && !stable {
        return Err(Error::new(
            Status::GuestFailure,
            "engine_unstable",
            format!(
                "Engine was not stable for the {} s window: {}",
                req.observe.as_secs(),
                problems_of(&report).join("; ")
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

fn problems_of(report: &Value) -> Vec<String> {
    report["observations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["name"] == "engine_process")
        .and_then(|o| o["detail"]["problems"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect()
}

#[derive(Debug, Clone)]
pub enum GuestUntil {
    Access,
    ServiceActive(String),
    /// None for whichever unit runs Engine in this guest.
    EngineRunning(Option<String>),
}

/// Wait for a guest condition. A timeout ends only the wait; the session is
/// left as it is.
pub fn wait(repo: &Repo, id: &str, until: &GuestUntil, timeout: Duration) -> Result<Value> {
    let started = Instant::now();
    let deadline = started + timeout;
    if let GuestUntil::ServiceActive(u) | GuestUntil::EngineRunning(Some(u)) = until {
        guest::check_unit(u)?;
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
                GuestUntil::ServiceActive(_) | GuestUntil::EngineRunning(_) => {
                    let u = match until {
                        GuestUntil::ServiceActive(u) | GuestUntil::EngineRunning(Some(u)) => u.clone(),
                        _ => {
                            if resolved.is_none() {
                                resolved = guest::engine_unit(&r, &target, step);
                            }
                            resolved.clone().unwrap_or_else(|| guest::ENGINE_UNITS[0].to_string())
                        }
                    };
                    match guest::unit_probe(&r, &target, &u, step) {
                        Ok(p) => {
                            let done =
                                p.active() && (matches!(until, GuestUntil::ServiceActive(_)) || p.engine().is_some());
                            if done {
                                return Ok(json!({ "probe": p, "elapsed_ms": started.elapsed().as_millis() }));
                            }
                            last = serde_json::to_value(&p).unwrap_or_default();
                        }
                        Err(e) => last = json!({ "error": e.code, "message": e.message }),
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::timeout(
                "wait_timeout",
                format!("session {id} did not reach the state in time; it continues"),
            )
            .with_details(json!({ "state": eff, "last": last })));
        }
        std::thread::sleep(Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: u128, restarts: u32, engine: Option<(i32, u64)>) -> Sample {
        Sample {
            t_ms: t,
            ok: true,
            boot_id: Some("b".into()),
            active_state: Some("active".into()),
            sub_state: Some("running".into()),
            n_restarts: Some(restarts),
            main_pid: Some(400),
            engine: engine.map(|(pid, st)| GuestProc {
                pid,
                start_ticks: st,
                exe: guest::ENGINE_EXE.into(),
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
        replaced[2].engine = Some(GuestProc {
            pid: 420,
            start_ticks: 99,
            exe: guest::ENGINE_EXE.into(),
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
    }
}
