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
//! read at the start and the end of the window. MPC, Force and MPC Sample can have a
//! preloaded one in its place, which gives UI responsiveness alone. The same look checks the
//! guest's manifest against the instance's and the mods the live Engine
//! registered against the manifest.
//!
//! A guest still running from a snapshot is also held to what it was when the
//! snapshot was made, as `restored_app`: the same process, threads and audio
//! streams. An application can lose a thread to the pause and look stable by
//! every ordinary rule, as MPC's audio watchdog can kill one. That decides
//! whether it is stable until it has passed once; after that a test may restart
//! the application or make it reopen its audio, so it is only reported.

use crate::collect;
use crate::error::{Error, Result, Status};
use crate::guest::{self, GuestApp, GuestLook, GuestProc, SshTarget, UnitProbe};
use crate::identity;
use crate::instance::Repo;
use crate::qmp::Qmp;
use crate::restore::Baseline;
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
    /// The restore attempt the supervisor observes, None for anyone else.
    pub attempt: Option<u32>,
}

/// Every observation health reports, the names --require takes.
pub const OBSERVATIONS: &[&str] = &[
    "vm",
    "guest_access",
    "app_process",
    "engine_process",
    "restored_app",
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

fn lost(s: &Sample) -> String {
    format!(
        "observation lost at {} ms: {}",
        s.t_ms,
        s.error.as_deref().unwrap_or("no answer")
    )
}

/// Why a window of samples is not a stable application, or nothing if it is.
/// `name` is what the reasons call it: Engine, MPC, MPC Sample. `restarts` is
/// how often the unit had restarted before the window counts: none, except where
/// the snapshot a guest resumed from had some.
pub fn stability_problems(
    samples: &[Sample],
    observe: Duration,
    interval: Duration,
    name: &str,
    restarts: u32,
) -> Vec<String> {
    let mut why = Vec::new();
    if samples.is_empty() {
        return vec!["no samples".into()];
    }
    // The first look that answered is what the others are held to. One that did
    // not says nothing about the boot or the application, and fails below.
    let Some(first) = samples.iter().find(|s| s.ok) else {
        return samples.iter().map(lost).collect();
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
            why.push(lost(s));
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
        if s.n_restarts != Some(restarts) {
            let was = if restarts > 0 {
                format!(", {restarts} in the snapshot")
            } else {
                String::new()
            };
            why.push(format!(
                "{} restarts at {} ms{was}",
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
    /// A restored guest's, with its threads and PCMs.
    Restored(GuestLook),
}

impl Look {
    fn unit(&self) -> Option<&UnitProbe> {
        match self {
            Look::Unit(p) => Some(p),
            Look::Boot(_) => None,
            Look::Restored(l) => l.probe.as_ref(),
        }
    }

    fn boot_id(&self) -> &str {
        match self {
            Look::Unit(p) => &p.boot_id,
            Look::Boot(b) => b,
            Look::Restored(l) => &l.boot_id,
        }
    }

    fn restored(&self) -> Option<&GuestLook> {
        match self {
            Look::Restored(l) => Some(l),
            _ => None,
        }
    }
}

/// Threads of a pool that ends its idle workers, by name: one of these gone says
/// nothing. Qt's default QThreadPool names its workers so and ends one idle for
/// 30 s; on an idle JP24 and JC11S with Engine 5.4.0 they come and go, while none
/// of MPC Sample 1.4.0's 20 threads does.
const EXPIRING_THREADS: &[&str] = &["Thread (pooled)"];

/// Threads an application ends and starts again while healthy, by the 15 bytes
/// the kernel keeps of their names: one gone is no failure when the last look has
/// as many of them as the snapshot. MPC 3.11.0 on an idle ACVA replaces its JUCE
/// MIDI threads whenever it scans its ports.
const REPLACED_THREADS: &[&str] = &["JUCE MIDI Input", "MIDI Out: JUCE "];

/// What the samples of a restored guest show against its snapshot's baseline.
#[derive(Debug, Default, PartialEq)]
pub struct RestoredFindings {
    /// What fails it.
    pub problems: Vec<String>,
    /// What is only reported.
    pub notes: Vec<String>,
}

/// Hold the looks, each with its time in the window, to the baseline. Every
/// finding is said once, at the first look that shows it.
pub fn restored_findings(b: &Baseline, looks: &[(u128, &GuestLook)], app: &GuestApp, name: &str) -> RestoredFindings {
    let mut f = RestoredFindings::default();
    let Some(was) = &b.app else { return f };
    let was_running = guest::process_of(was);
    if let Some((t, n)) = looks
        .iter()
        .map(|(t, l)| (t, l.n_restarts()))
        .find(|(_, n)| b.n_restarts.is_some() && *n != b.n_restarts)
    {
        f.problems.push(format!(
            "{} restarts at {t} ms, {} in the snapshot",
            n.map_or("unknown".to_string(), |n| n.to_string()),
            b.n_restarts.unwrap_or_default()
        ));
    }
    if let Some((t, now)) = looks
        .iter()
        .map(|(t, l)| (t, l.app(app)))
        .find(|(_, p)| *p != Some(&was_running))
    {
        f.problems.push(match now {
            None => format!("{name} (pid {}) gone at {t} ms", was.pid),
            Some(p) => format!("{name} is pid {} at {t} ms, not the snapshot's pid {}", p.pid, was.pid),
        });
        // Its threads and streams went with it.
        return f;
    }
    for th in &b.threads {
        let Some((t, _)) = looks.iter().find(|(_, l)| !l.has_thread(was.pid, th)) else {
            continue;
        };
        let what = format!("thread {} ({}) gone at {t} ms", th.name, th.tid);
        if EXPIRING_THREADS.contains(&th.name.as_str()) {
            f.notes.push(format!("{what}, a pool worker"));
        } else if REPLACED_THREADS.contains(&th.name.as_str())
            && looks.last().is_some_and(|(_, l)| {
                let now = l.threads.iter().filter(|(p, x, _)| *p == was.pid && x.name == th.name);
                now.count() >= b.threads.iter().filter(|x| x.name == th.name).count()
            })
        {
            f.notes.push(format!("{what}, replaced"));
        } else {
            f.problems.push(what);
        }
    }
    if let Some((t, _)) = looks.iter().find(|(_, l)| l.state(was.pid) == Some("T")) {
        f.problems.push(format!("{name} is stopped at {t} ms"));
    }
    for pcm in &b.pcms {
        pcm_findings(&mut f, pcm, looks);
    }
    f
}

fn pcm_findings(f: &mut RestoredFindings, pcm: &crate::restore::Pcm, looks: &[(u128, &GuestLook)]) {
    let id = &pcm.id;
    let seen: Vec<_> = looks
        .iter()
        .map(|(t, l)| (*t, l.pcms.iter().find(|p| p.id == *id)))
        .collect();
    if let Some((t, _)) = seen.iter().find(|(_, p)| p.is_none_or(|p| p.state == "closed")) {
        f.problems.push(format!("PCM {id} closed at {t} ms"));
        return;
    }
    let seen: Vec<_> = seen.into_iter().filter_map(|(t, p)| Some((t, p?))).collect();
    let paused = |p: &guest::PcmLook| p.state != "RUNNING";
    if let Some(w) = seen.windows(2).find(|w| paused(w[0].1) && paused(w[1].1)) {
        f.problems
            .push(format!("PCM {id} {} from {} ms to {} ms", w[0].1.state, w[0].0, w[1].0));
    } else {
        for (t, p) in seen.iter().filter(|(_, p)| paused(p)) {
            f.notes.push(format!("PCM {id} {} at {t} ms alone", p.state));
        }
    }
    let changed = |w: &[(u128, &guest::PcmLook)]| w[0].1.hw_ptr.zip(w[1].1.hw_ptr).is_some_and(|(a, b)| a != b);
    // Between two looks of the window's later half, or one that froze after its
    // first steps would pass; between the last two when that half has fewer.
    // Any change counts, a step back as well: an underrun that is recovered
    // from resets the pointer, on an armv7 guest under TCG between most looks.
    let half = seen.first().zip(seen.last()).map_or(0, |(a, b)| a.0 + (b.0 - a.0) / 2);
    let late = seen.iter().position(|(t, _)| *t >= half).unwrap_or(0);
    let late = &seen[late.min(seen.len().saturating_sub(2))..];
    if pcm.moving && !late.windows(2).any(changed) {
        f.problems.push(if seen.len() < 2 {
            format!("one look cannot show PCM {id} moving")
        } else if let Some(w) = seen.windows(2).rev().find(|w| changed(w)) {
            format!("PCM {id} stopped moving by {} ms", w[1].0)
        } else {
            format!("PCM {id} never moved")
        });
    }
    if let Some(w) = seen
        .windows(2)
        .find(|w| w[0].1.hw_ptr.zip(w[1].1.hw_ptr).is_some_and(|(a, b)| b < a))
    {
        f.notes.push(format!("PCM {id}'s pointer went back by {} ms", w[1].0));
    }
    if let Some(w) = seen.windows(2).find(|w| w[0].1.trigger != w[1].1.trigger) {
        f.notes.push(format!("PCM {id} was started again by {} ms", w[1].0));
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
    guest::running_for(&r, req.attempt)?;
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
    let manifest_read = identity::session_manifest(&r);
    let app_probe = identity::preloads_probe(identity::manifest_of(&manifest_read));
    let early = (app.is_engine() || identity::has_preloaded_probe(identity::manifest_of(&manifest_read)))
        .then(|| identity::probe(&r, &target, None, Instant::now() + Duration::from_secs(10)).ok())
        .flatten();
    let resumed_from = r.baseline().cloned();
    let started = Instant::now();
    let window_end = started + req.observe;
    let mut samples = Vec::new();
    // What the restored checks need of every look but the last.
    let mut looks: Vec<(u128, Look)> = Vec::new();
    // Every interval from the start, and once more at the end of the window,
    // so the last sample is never short of it.
    let mut again = false;
    let (probe_at, probe) = loop {
        let t = Instant::now();
        let until = t + Duration::from_secs(5);
        let p = match unit {
            _ if resumed_from.is_some() => guest::look(&r, &target, unit, &app, req.attempt, until).map(Look::Restored),
            Some(u) => guest::unit_probe(&r, &target, u, &app, until).map(Look::Unit),
            None => guest::boot_probe(&r, &target, until).map(Look::Boot),
        };
        samples.push(sample_of(t.duration_since(started).as_millis(), &p, &app));
        // A stream that is not running in the last look alone may be recovering
        // or gone, and one more look tells which.
        let halted = |l: &Look| {
            let b = resumed_from.as_ref().zip(l.restored());
            b.is_some_and(|(b, l)| {
                b.pcms
                    .iter()
                    .any(|w| l.pcms.iter().any(|p| p.id == w.id && p.state != "RUNNING"))
            })
        };
        if t >= window_end && (again || !p.as_ref().is_ok_and(halted)) {
            break (t, p);
        }
        again = t >= window_end;
        if req.attempt.is_some() {
            guest::running_for(&session::find(repo, id)?, req.attempt)?;
        }
        if let Ok(l @ Look::Restored(_)) = p {
            looks.push((t.duration_since(started).as_millis(), l));
        }
        std::thread::sleep(if again {
            Duration::from_secs(1)
        } else {
            (t + req.interval)
                .min(window_end)
                .saturating_duration_since(Instant::now())
        });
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
            &collect::quit_lines_script(u, app.is_engine()),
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
        // journalctl prints the oldest first, so what a cut takes is the newest,
        // a crash a moment ago among it.
        Some(Ok(o)) if !collect::quit_lines_whole(&o) => obs(
            "quit_history",
            "journal",
            "unavailable",
            Some(qat),
            json!({
                "error": "journal_incomplete",
                "message": "the unit's journal did not come back whole",
                "bytes": o.stdout.len(),
                "truncated": o.truncated,
                "stderr": o.stderr,
            }),
        ),
        Some(Ok(o)) => {
            let mut lines = o.stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
            let events = collect::quit_events(&r, unit.unwrap_or_default(), app.is_engine(), &mut lines);
            starts = Some(events.iter().filter(|e| e.kind == "unit_started").count());
            let exits = events
                .iter()
                // The origin's are not this session's.
                .filter(|e| {
                    !e.origin
                        && matches!(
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
            .filter(|o| o.exit_code == 0 && !o.truncated)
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
    let restored = RestoredCheck::of(
        &r,
        resumed_from.as_ref(),
        &app,
        name.as_deref(),
        &looks,
        &samples,
        &probe,
    );
    // While the snapshot's process lives its unit has restarted as often as it
    // had then. Without a baseline the first look has to do for that: the count
    // is the origin's, and says nothing about this guest.
    let restarts = resumed_from
        .as_ref()
        .filter(|b| {
            b.app.as_ref().is_some_and(|a| {
                samples.iter().find(|s| s.ok).and_then(|s| s.app.as_ref()) == Some(&guest::process_of(a))
            })
        })
        .and_then(|b| b.n_restarts)
        .or_else(|| {
            let v = r.restored().filter(|v| v.baseline.is_none());
            v.and(samples.iter().find(|s| s.ok)).and_then(|s| s.n_restarts)
        })
        .unwrap_or(0);
    let problems = name.as_ref().map(|n| {
        let mut p = stability_problems(&samples, req.observe, req.interval, n, restarts);
        p.extend(restored.iter().filter(|c| c.decides).flat_map(|c| c.problems.clone()));
        p
    });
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

    if let Some(c) = restored {
        // One look shows nothing lasting.
        if c.decides && stable == Some(true) && samples.len() > 1 {
            session::update_attempt(&r.paths, req.attempt, |r| {
                if r.resets == 0
                    && let Some(v) = &mut r.restore
                {
                    v.verified_at = Some(session::now());
                }
            })?;
        }
        observations.push(obs("restored_app", "baseline", c.status, Some(probe_at), c.detail));
    }
    observations.push(quit_obs);
    if r.restored().is_some() {
        // Kept for the record alone; a clock that could not be read says nothing
        // about the application.
        let _ = guest::check_clock(&r, &target, req.attempt, Instant::now() + Duration::from_secs(20));
    }

    // Identity, registrations and the probe, from one look at the guest after
    // the window, against the live application the last sample saw.
    let iat = Instant::now();
    let live = probe.as_ref().ok().and_then(Look::unit).and_then(|p| app_of(p, &app));
    let manifest = identity::manifest_of(&manifest_read);
    let session_build = r.identity["instance_build"]["build_id"].as_str();
    let late = identity::probe(&r, &target, live.as_ref().map(|e| e.pid), iat + Duration::from_secs(10));
    let probe_source = if app_probe { "app_probe" } else { "montero_probe" };
    let mut last_check = json!(null);
    match &late {
        Ok(g) => {
            // The process the last sample saw may have gone since; a heartbeat
            // the collector still holds from it is not this moment's.
            let probe_boot = probe.as_ref().map(|p| p.boot_id().to_string()).unwrap_or_default();
            let live = live.clone().filter(|e| g.engine_still(e, &probe_boot));
            let mut check = identity::manifest_check(&manifest_read, &g.manifest, session_build);
            identity::check_library(&mut check, manifest, g);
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
            let p = identity::probe_report(
                &app,
                manifest,
                g,
                live.as_ref(),
                early.as_ref(),
                req.stale_after,
                identity::Resumed::of(&r).as_ref(),
            )
            .seen_by(probe.as_ref().ok().and_then(Look::unit), &app);
            let probe_at = if app_probe { Some(iat) } else { at };
            observations.push(obs(
                "health_collector",
                "collector",
                p.collector.0,
                probe_at,
                p.collector.1.clone(),
            ));
            observations.push(obs(
                "ui_responsiveness",
                probe_source,
                p.ui_responsiveness.0,
                probe_at,
                p.ui_responsiveness.1.clone(),
            ));
            observations.push(obs(
                "initialization",
                probe_source,
                p.initialization.0,
                // Never looked for where the probe cannot report it.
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
                ("ui_responsiveness", probe_source),
                ("initialization", probe_source),
            ] {
                // The manifest alone says what a build without the preloaded probe lacks.
                let probes = matches!(name, "health_collector" | "ui_responsiveness" | "initialization");
                let asked = name != "initialization" && identity::has_preloaded_probe(manifest);
                observations.push(if name == "build_identity" || app.is_engine() || (probes && asked) {
                    obs(name, source, "unavailable", Some(iat), d.clone())
                } else if app_probe && probes {
                    let app = app.application.as_ref().map(|a| a.name()).unwrap_or_default();
                    let (status, detail) = identity::preloaded_initialization(manifest, &app);
                    obs(name, source, status, None, detail)
                } else {
                    obs(name, source, "unsupported", None, identity::not_engine(&app.family))
                });
            }
        }
    }
    if !last_check.is_null() {
        let _ = session::update_attempt(&r.paths, req.attempt, |rec| {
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
    // Observed only of a guest still running from a snapshot.
    if req.require.iter().any(|n| n == "restored_app") && !observations.iter().any(|o| o.name == "restored_app") {
        unmet.push("restored_app is not observed: this session's guest does not run from a snapshot".into());
    }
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
    if req.attempt.is_some() && session::find(repo, id)?.restored().is_none() {
        return Err(Error::new(
            Status::GuestFailure,
            "app_unstable",
            "the restored guest reset while it was observed",
        )
        .with_details(report));
    }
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

/// `restored_app`, as health reports it and counts it.
struct RestoredCheck {
    status: &'static str,
    detail: Value,
    problems: Vec<String>,
    /// Whether the problems decide if the application is stable.
    decides: bool,
}

impl RestoredCheck {
    /// None for a guest that booted in this session, or has since the restore.
    fn of(
        r: &Record,
        base: Option<&Baseline>,
        app: &GuestApp,
        name: Option<&str>,
        looks: &[(u128, Look)],
        samples: &[Sample],
        last: &Result<Look>,
    ) -> Option<RestoredCheck> {
        let v = r.restored()?;
        let none = |reason: String| {
            Some(RestoredCheck {
                status: "unavailable",
                detail: json!({ "snapshot": v.snapshot, "verified_at": v.verified_at, "decides": false, "reason": reason }),
                problems: Vec::new(),
                decides: false,
            })
        };
        let Some(b) = base else {
            return none(
                v.baseline_problem
                    .clone()
                    .unwrap_or_else(|| "the snapshot has no baseline".into()),
            );
        };
        let (Some(was), Some(name)) = (&b.app, name) else {
            return none("the application did not run when the snapshot was made".into());
        };
        let end = samples.last().map_or(0, |s| s.t_ms);
        let seen: Vec<(u128, &GuestLook)> = looks
            .iter()
            .map(|(t, l)| (*t, l))
            .chain(last.as_ref().ok().map(|l| (end, l)))
            .filter_map(|(t, l)| Some((t, l.restored()?)))
            .collect();
        if seen.is_empty() {
            return none("the guest could not be looked at".into());
        }
        // Rebooted, and the reset not recorded yet. What runs now may be
        // stable, and is not what was resumed.
        let f = match seen.iter().find(|(_, l)| l.boot_id != b.boot_id) {
            Some((t, l)) => RestoredFindings {
                problems: vec![format!(
                    "in boot {} at {t} ms, not the snapshot's {}",
                    l.boot_id, b.boot_id
                )],
                notes: Vec::new(),
            },
            None => restored_findings(b, &seen, app, name),
        };
        let decides = v.verified_at.is_none();
        Some(RestoredCheck {
            status: if f.problems.is_empty() { "ok" } else { "failed" },
            detail: json!({
                "snapshot": v.snapshot,
                "verified_at": v.verified_at,
                "decides": decides,
                "problems": f.problems,
                "notes": f.notes,
                "looks": seen.len(),
                "baseline": {
                    "taken_at": b.taken_at,
                    "app": was,
                    "n_restarts": b.n_restarts,
                    "threads": b.threads.len(),
                    "pcms": b.pcms,
                },
            }),
            problems: f.problems,
            decides,
        })
    }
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
    let r = session::find(repo, id)?;
    guest::not_busy(&r)?;
    let app = GuestApp::of(repo, &r)?;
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
        // One being snapshotted since the wait began is paused for a moment.
        if let Err(e) = guest::not_busy(&r) {
            last = json!({ "error": e.code, "message": e.message });
        } else if eff == SessionState::Running {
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
        super::stability_problems(samples, observe, interval, "Engine", 0)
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
        // A first look that never answered is a lost observation and nothing
        // else: not a missing application, nor a reboot at the next look.
        let mut late: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, Some((420, 9)))).collect();
        (late[0].ok, late[0].boot_id, late[0].app) = (false, None, None);
        assert_eq!(stability_problems(&late, w, i), ["observation lost at 0 ms: no answer"]);
        assert_eq!(
            stability_problems(&late[..1], w, i),
            ["observation lost at 0 ms: no answer"]
        );
        let short = vec![s(0, 0, Some((420, 9)))];
        assert!(!stability_problems(&short, Duration::from_secs(10), i).is_empty());
        // One sample at the start and one at the end, for a long interval.
        let wide = vec![s(0, 0, Some((420, 9))), s(3000, 0, Some((420, 9)))];
        assert!(stability_problems(&wide, w, Duration::from_secs(15)).is_empty());
        assert!(!stability_problems(&wide[..1], w, Duration::from_secs(15)).is_empty());
        // The reasons name the application, and say Engine only of Engine.
        let named = |s: &[Sample]| super::stability_problems(s, w, i, "MPC Sample", 0).join("; ");
        assert!(named(&replaced).contains("MPC Sample replaced by pid 420 at 2000 ms"));
        assert!(named(&wrapper_only).contains("no MPC Sample process in the unit's cgroup"));
        let gone: Vec<Sample> = (0..4).map(|n| s(n * 1000, 0, (n < 2).then_some((420, 9)))).collect();
        assert!(named(&gone).contains("MPC Sample gone at 2000 ms"));
        assert!(!named(&gone).contains("Engine"));
    }

    /// Engine 420 at 950 with two more threads and a stream, as a look sees it.
    fn look(ptr: u64) -> GuestLook {
        let mut text = "unit=engine.service\nboot_id=b\nuptime=100.0\nLoadState=loaded\nActiveState=active\n\
            SubState=running\nNRestarts=2\nMainPID=412\nproc=420 950 /usr/Engine/Engine\n"
            .to_string();
        for (tid, start, name) in [
            (420, 950, "Engine"),
            (431, 960, "AudioRender (1)"),
            (440, 970, "Thread (pooled)"),
        ] {
            text += &format!(
                "/proc/420/task/{tid}/stat:{tid} ({name}) S 1{} {start} 0\n",
                " 0".repeat(17)
            );
        }
        for field in [
            "state: RUNNING",
            "owner_pid: 431",
            "trigger_time: 61.5",
            &format!("hw_ptr: {ptr}"),
        ] {
            text += &format!("/proc/asound/card0/pcm0p/sub0/status:{field}\n");
        }
        guest::parse_look(&text, 0).unwrap()
    }

    #[test]
    fn what_a_restore_changed() {
        let app = GuestApp {
            family: "engine".into(),
            arch: "arm64".into(),
            application: Some(crate::registry::Application {
                units: vec!["engine.service".into()],
                executables: vec!["/usr/Engine/Engine".into()],
            }),
        };
        let first = look(0);
        let b = Baseline {
            n_restarts: Some(2),
            app: Some(crate::restore::BaselineApp {
                pid: 420,
                start_ticks: 950,
                exe: "/usr/Engine/Engine".into(),
                state: "S".into(),
            }),
            threads: first.threads.iter().map(|(_, t, _)| t.clone()).collect(),
            pcms: vec![crate::restore::Pcm {
                id: "card0/pcm0p/sub0".into(),
                owner_pid: Some(431),
                moving: true,
            }],
            ..Default::default()
        };
        // Four looks a second apart, after `change` had each with its number.
        let of = |change: &dyn Fn(usize, &mut GuestLook)| {
            let mut looks: Vec<GuestLook> = (0..4).map(|n| look(1000 + 48_000 * n)).collect();
            looks.iter_mut().enumerate().for_each(|(n, l)| change(n, l));
            let looks: Vec<(u128, &GuestLook)> = looks.iter().enumerate().map(|(n, l)| (n as u128 * 1000, l)).collect();
            restored_findings(&b, &looks, &app, "Engine")
        };
        let fails = |change: &dyn Fn(usize, &mut GuestLook), why: &str| {
            let f = of(change);
            assert_eq!(f.problems, [why], "{:?}", f.notes);
        };
        let notes = |change: &dyn Fn(usize, &mut GuestLook), what: &str| {
            let f = of(change);
            assert!(f.problems.is_empty(), "{:?}", f.problems);
            assert_eq!(f.notes, [what]);
        };
        assert_eq!(of(&|_, _| ()), RestoredFindings::default());

        fails(
            &|n, l| l.probe.as_mut().unwrap().n_restarts = Some(if n < 2 { 2 } else { 3 }),
            "3 restarts at 2000 ms, 2 in the snapshot",
        );
        fails(
            &|n, l| l.probe.as_mut().unwrap().procs[0].start_ticks += (n == 1) as u64,
            "Engine is pid 420 at 1000 ms, not the snapshot's pid 420",
        );
        fails(
            &|n, l| l.probe.as_mut().unwrap().procs.truncate((n < 3) as usize),
            "Engine (pid 420) gone at 3000 ms",
        );
        fails(
            &|n, l| l.threads.retain(|t| n < 1 || t.1.tid != 431),
            "thread AudioRender (1) (431) gone at 1000 ms",
        );
        // Another under the same number, and one that only has another name.
        fails(
            &|_, l| l.threads[1].1.start_ticks = 9_999,
            "thread AudioRender (1) (431) gone at 0 ms",
        );
        assert_eq!(
            of(&|_, l| l.threads[1].1.name = "J:I:1".into()),
            RestoredFindings::default()
        );
        notes(
            &|_, l| l.threads.truncate(2),
            "thread Thread (pooled) (440) gone at 0 ms, a pool worker",
        );
        // MPC's MIDI threads come back under other numbers, and have to.
        let mut midi = b.clone();
        midi.threads[1].name = "JUCE MIDI Input".into();
        let of_midi = |last: bool| {
            let mut looks: Vec<GuestLook> = (0..4).map(|n| look(1000 + 48_000 * n)).collect();
            for (n, l) in looks.iter_mut().enumerate() {
                l.threads[1].1.name = "JUCE MIDI Input".into();
                match n {
                    0 => {}
                    3 if last => (l.threads[1].1.tid, l.threads[1].1.start_ticks) = (900, 9_999),
                    _ => drop(l.threads.remove(1)),
                }
            }
            let looks: Vec<(u128, &GuestLook)> = looks.iter().enumerate().map(|(n, l)| (n as u128 * 1000, l)).collect();
            restored_findings(&midi, &looks, &app, "MPC")
        };
        let gone = "thread JUCE MIDI Input (431) gone at 1000 ms";
        let f = of_midi(true);
        assert_eq!((f.problems.len(), f.notes), (0, vec![format!("{gone}, replaced")]));
        assert_eq!(of_midi(false).problems, [gone]);
        fails(
            &|n, l| l.threads[0].2 = if n == 3 { "T" } else { "S" }.into(),
            "Engine is stopped at 3000 ms",
        );

        let pcm = "card0/pcm0p/sub0";
        fails(
            &|n, l| l.pcms.truncate((n != 2) as usize),
            &format!("PCM {pcm} closed at 2000 ms"),
        );
        fails(
            &|n, l| l.pcms[0].state = if n == 2 { "closed" } else { "RUNNING" }.into(),
            &format!("PCM {pcm} closed at 2000 ms"),
        );
        fails(
            &|n, l| l.pcms[0].state = if n == 1 || n == 2 { "XRUN" } else { "RUNNING" }.into(),
            &format!("PCM {pcm} XRUN from 1000 ms to 2000 ms"),
        );
        notes(
            &|n, l| l.pcms[0].state = if n == 1 { "XRUN" } else { "RUNNING" }.into(),
            &format!("PCM {pcm} XRUN at 1000 ms alone"),
        );
        fails(&|_, l| l.pcms[0].hw_ptr = Some(7), &format!("PCM {pcm} never moved"));
        fails(
            &|n, l| l.pcms[0].hw_ptr = Some(if n == 0 { 7 } else { 9 }),
            &format!("PCM {pcm} stopped moving by 1000 ms"),
        );
        // The step into the later half is not one within it, and neither is a
        // pointer that was not there before.
        for ptrs in [[Some(1), Some(2), Some(3), Some(3)], [Some(1), Some(2), None, Some(3)]] {
            let f = of(&|n, l| l.pcms[0].hw_ptr = ptrs[n]);
            assert!(f.problems[0].contains("stopped moving by"), "{f:?}");
        }
        // Two looks are both the half and the whole.
        let (x, y) = (look(7), look(8));
        assert_eq!(
            restored_findings(&b, &[(0, &x), (900, &y)], &app, "Engine"),
            RestoredFindings::default()
        );
        notes(
            &|n, l| l.pcms[0].hw_ptr = Some([5000, 6000, 10, 700][n]),
            &format!("PCM {pcm}'s pointer went back by 2000 ms"),
        );
        notes(
            &|n, l| l.pcms[0].trigger = if n < 2 { "61.5" } else { "99.1" }.into(),
            &format!("PCM {pcm} was started again by 2000 ms"),
        );
        // One that stood still in the snapshot may go on doing so.
        let mut still = b.clone();
        still.pcms[0].moving = false;
        let (x, y) = (look(7), look(7));
        assert_eq!(
            restored_findings(&still, &[(0, &x), (1000, &y)], &app, "Engine"),
            RestoredFindings::default()
        );
        // A single look shows no movement, and no application was recorded.
        assert_eq!(
            restored_findings(&b, &[(0, &x)], &app, "Engine").problems,
            [format!("one look cannot show PCM {pcm} moving")]
        );
        assert_eq!(
            restored_findings(&Baseline::default(), &[(0, &x)], &app, "Engine"),
            RestoredFindings::default()
        );
        // Two restarts are this process's normal.
        let two: Vec<Sample> = (0..4).map(|n| s(n * 1000, 2, Some((420, 950)))).collect();
        let of = |n| super::stability_problems(&two, Duration::from_secs(3), Duration::from_secs(1), "Engine", n);
        assert!(of(2).is_empty() && !of(0).is_empty());
    }
}
