//! Making a snapshot of a running session, and undoing one that did not work.
//!
//! The guest is paused, QEMU saves its state into the session's overlays, the
//! overlays are copied, the state is deleted from the session's own and the
//! guest goes on. Copying under the pause is what makes disks and memory agree;
//! deleting the state again keeps the layer an ordinary one, to boot cold.
//!
//! The session has to outlive whatever goes wrong here. Before the guest is
//! paused its record holds an `operation` saying who is at it and what there is
//! to undo, and it goes only once QEMU has acknowledged that the guest runs. The
//! supervisor finds one whose maker died or gave up and does the same undoing,
//! so the worst a killed client leaves is a pause of a few seconds.

use crate::compat_record::{self, Compat};
use crate::error::{Error, Result, Status};
use crate::instance::Repo;
use crate::network::{Network, Recorded};
use crate::process;
use crate::qmp::Qmp;
use crate::restore::{Baseline, DiskFile, DiskMode, Disks, Operation, SnapshotMade};
use crate::session::{self, Paths, Record, SessionState};
use crate::{guest, store};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct CreateRequest<'a> {
    pub repo: &'a Repo,
    pub session: &'a str,
    pub name: &'a str,
    /// For all of it. The guest is resumed when it runs out.
    pub timeout: Duration,
}

/// How far apart the two looks at the application are. A thread or a PCM in
/// both is there to stay as far as a restore is concerned.
const LOOK_GAP: Duration = Duration::from_secs(2);

/// Room for the state of the devices, beside the guest's memory.
const DEVICE_STATE: u64 = 64 << 20;

/// What had to hold for a snapshot of this session, worked out while it runs.
struct Ready {
    record: Record,
    /// The instance's, shared, as every session on a layer has it. The
    /// session's own ends with its QEMU, and a build that got in then would
    /// not see what is still being made.
    _instance: session::InstanceLock,
    dir: PathBuf,
    files: Vec<PathBuf>,
    qemu_img: PathBuf,
    base: compat_record::Base,
    compat: Compat,
    /// Most the saved state can take.
    state_bytes: u64,
}

/// Make snapshot NAME of a running session on a layer.
pub fn create(req: CreateRequest) -> Result<Value> {
    let deadline = Instant::now() + req.timeout;
    store::check_name(store::What::Snapshot, req.name)?;
    store::sweep_partials(req.repo);
    let record = session::find(req.repo, req.session)?;
    let instance = record.instance.clone();
    let taken = store::entry_dir(req.repo, store::What::Snapshot, &instance, req.name)?;
    if taken.exists() {
        return Err(exists(&instance, req.name));
    }
    let ready = check(record)?;
    let paths = ready.record.paths.clone();

    // Claimed inside one update, so of two creators one sees the other.
    let tag = format!("qengine-{}", &session::new_id()?[2..]);
    let me = process::identify(std::process::id() as i32);
    let op = Operation {
        kind: "snapshot_create".into(),
        name: req.name.into(),
        tag: tag.clone(),
        by: me,
        phase: "checking".into(),
        started_at: session::now(),
        ..Default::default()
    };
    let mut refused = None;
    session::update(&paths, |r| {
        refused = claimable(r).err();
        if refused.is_none() {
            r.operation = Some(op.clone());
            r.event(format!("creating snapshot {}", req.name));
        }
    })?;
    if let Some(e) = refused {
        return Err(e);
    }
    let mut maker = Maker {
        paths: paths.clone(),
        op,
        qmp: None,
        deadline,
    };
    let done = maker.make(&req, &ready);
    match done {
        Ok(v) => Ok(v),
        Err(e) => Err(maker.failed(e)),
    }
}

fn exists(instance: &str, name: &str) -> Error {
    Error::conflict(
        "snapshot_exists",
        format!("{instance} already has a snapshot {name}; remove it or choose another name"),
    )
    .with_details(json!({ "snapshot": name }))
}

/// Whether a snapshot may be begun, from the record alone.
fn claimable(r: &Record) -> Result<()> {
    guest::running(r)?;
    if r.stop_requested_at.is_some() || r.state != SessionState::Running {
        return Err(Error::conflict(
            "session_not_running",
            format!("session {} is stopping", r.id),
        ));
    }
    if !r.supervisor.as_ref().is_some_and(process::alive) {
        // It is what would resume the guest if this process died.
        return Err(Error::conflict(
            "session_unsupervised",
            format!("session {} has lost its supervisor; stop it", r.id),
        ));
    }
    // A finger on the screen would be in the snapshot, with nobody to lift it.
    crate::input::claimable(r)
}

/// Everything that can refuse a snapshot without the guest noticing.
fn check(record: Record) -> Result<Ready> {
    claimable(&record)?;
    let r = &record;
    let disks = r.disks.clone().unwrap_or_default();
    let dir = match (&disks.mode, &disks.directory) {
        (DiskMode::Layer | DiskMode::Copy, Some(d)) => d.clone(),
        _ => {
            return Err(Error::conflict(
                "layer_needed",
                format!(
                    "session {} is not on a layer; a snapshot needs one, so start the instance with --layer",
                    r.id
                ),
            )
            .with_details(json!({ "disks": disks.mode })));
        }
    };
    let unsupported = |code: &str, message: String| {
        Error::unsupported(
            "snapshot_unsupported",
            format!("no snapshots with this launch: {message}"),
        )
        .with_details(json!({ "session": r.id, "reasons": [{ "code": code, "message": message }] }))
    };
    let support = &r.snapshot_support;
    if support["snapshots"] == "unsupported" {
        let why: Vec<&str> = support["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n["message"].as_str())
            .collect();
        return Err(Error::unsupported(
            "snapshot_unsupported",
            format!("no snapshots with this launch: {}", why.join("; ")),
        )
        .with_details(json!({ "session": r.id, "reasons": support["reasons"] })));
    }

    let pid = r.qemu.as_ref().map_or(0, |q| q.pid);
    let planned: Vec<&str> = r.launch["qemu_argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let live = process::argv(pid).unwrap_or_default();
    if live.len() != planned.len() || live.iter().zip(&planned).skip(1).any(|(a, b)| a != b) {
        return Err(unsupported(
            "unplanned_arguments",
            "QEMU runs with other arguments than its session recorded, as a wrapper's would be, and a restore could not repeat them".into(),
        ));
    }

    // QEMU and the kernels as they were at launch. Nothing kept their digests
    // then, so files changed since are refused rather than recorded as what
    // the guest runs.
    let build_id = r.summary["build_id"].as_str();
    let mut facts = compat_record::facts(&r.launch)?;
    let changed = |what: &str| {
        Error::conflict(
            "launch_changed",
            format!(
                "{what} is not what session {} was started with; stop it and start again",
                r.id
            ),
        )
        .with_details(json!({ "session": r.id, "changed": what }))
    };
    // In whole seconds, as the record has it. The change time as well as the
    // modification time, which `cp -p` and an unpacked package set back.
    let created = session::unix_now().saturating_sub(session::age_secs(r.started_at.as_ref().unwrap_or(&r.created_at)));
    let since = |path: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map_or(true, |m| m.mtime().max(m.ctime()) > created as i64)
    };
    for what in ["kernel", "initrd"] {
        let path = r.launch[what]["path"]["value"].as_str().unwrap_or_default();
        if since(path.as_ref()) {
            return Err(changed(&format!("the {what} {path}")));
        }
    }
    let qemu = compat_record::qemu_binary(&r.launch)?;
    if since(&qemu) {
        return Err(changed(&format!("QEMU at {}", qemu.display())));
    }
    let mut q = Qmp::connect(&r.paths.qmp, Duration::from_secs(10))?;
    let v = q.execute("query-version", None)?;
    let version = format!("{}.{}.{}", v["qemu"]["major"], v["qemu"]["minor"], v["qemu"]["micro"]);
    if version != facts.qemu_version {
        return Err(changed(&format!(
            "QEMU, {version} then and {} now,",
            facts.qemu_version
        )));
    }
    let machine = q.execute("qom-get", Some(json!({ "path": "/machine", "property": "type" })))?;
    let machine = machine.as_str().unwrap_or_default();
    let machine = machine.strip_suffix("-machine").unwrap_or(machine);
    if machine.is_empty() {
        return Err(Error::internal("machine_unknown", "QEMU did not name its machine type"));
    }
    if machine != facts.machine {
        return Err(changed(&format!(
            "the machine type, {machine} then and {} now,",
            facts.machine
        )));
    }
    // A restore is held to the accelerator recorded here.
    let planned = r.launch["qemu"]["accel"]["value"].as_str().unwrap_or_default();
    let planned = planned.split(',').next().unwrap_or_default();
    let accel = r.accel_actual.as_deref().unwrap_or_default();
    if accel != planned {
        return Err(changed(&format!("the accelerator, {accel} and planned as {planned},")));
    }
    facts.machine = machine.to_string();
    drop(q);

    // Only now: hashing the files above takes a second or more, in which no
    // record says yet that anyone but the session has the instance.
    let instance = session::InstanceLock::acquire(&r.instance_dir, crate::restore::LockMode::Shared)?;
    if !instance.is_current(&r.instance_dir) {
        return Err(Error::conflict(
            "instance_busy",
            format!("{} was removed while it was being locked", r.instance),
        ));
    }
    let base = compat_record::base_of(&r.launch, build_id)?;
    if disks.mode == DiskMode::Layer {
        let was = store::LayerFile::read(&dir)?.base;
        let differs = was.differences(&base);
        if !differs.is_empty() {
            return Err(compat_record::base_changed(
                disks.layer.as_deref().unwrap_or_default(),
                &differs,
            ));
        }
    }
    session::drives_unchanged(r)?;
    let compat = Compat::of(&r.launch, &facts, build_id, r.summary["product"].as_str())?;
    let state_bytes = resident(pid)
        .unwrap_or(u64::MAX)
        .min(compat.memory_mib.saturating_mul(1 << 20))
        .saturating_add(DEVICE_STATE);
    Ok(Ready {
        _instance: instance,
        files: overlays(&disks).map(|f| f.path.clone()).collect(),
        qemu_img: store::qemu_img(&r.launch)?,
        base,
        compat,
        state_bytes,
        dir,
        record,
    })
}

/// The files that hold what the guest wrote. A read-only drive is the user's own
/// image, which a snapshot names and does not copy.
fn overlays(disks: &Disks) -> impl Iterator<Item = &DiskFile> {
    disks.files.iter().filter(|f| f.base.is_some())
}

/// Memory a process has, swapped out or not. A guest never writes most of its
/// RAM early on, and savevm leaves untouched pages out.
fn resident(pid: i32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kib = |key: &str| -> Option<u64> {
        let line = text.lines().find_map(|l| l.strip_prefix(key))?;
        line.trim().trim_end_matches("kB").trim().parse().ok()
    };
    Some((kib("VmRSS:")? + kib("VmSwap:").unwrap_or(0)) << 10)
}

struct Maker {
    paths: Paths,
    op: Operation,
    qmp: Option<Qmp>,
    deadline: Instant,
}

impl Maker {
    fn left(&self) -> Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::timeout(
                "snapshot_timeout",
                "the snapshot took longer than --timeout",
            ));
        }
        Ok(left)
    }

    /// Say what is about to be done, before it is.
    fn phase(&mut self, phase: &str) -> Result<()> {
        self.op.phase = phase.into();
        let op = self.op.clone();
        let mut lost = None;
        session::update(&self.paths, |r| {
            // The supervisor undoes only what looks abandoned, so this is a
            // session that ended, or a stop that is about to end it.
            if r.state != SessionState::Running || r.operation.as_ref().is_none_or(|o| o.tag != op.tag) {
                lost = Some(ended(r));
            } else {
                r.operation = Some(op);
            }
        })?;
        lost.map_or(Ok(()), Err)
    }

    /// Whether there is still time, and a session nobody has stopped.
    fn goes_on(&self) -> Result<()> {
        self.left()?;
        let r = session::read_record(&self.paths.dir)?;
        let mine = r
            .operation
            .as_ref()
            .is_some_and(|o| o.tag == self.op.tag && !o.abandoned);
        if mine && session::effective_state(&r) == SessionState::Running && r.stop_requested_at.is_none() {
            Ok(())
        } else {
            Err(ended(&r))
        }
    }

    fn qmp(&mut self) -> Result<&mut Qmp> {
        let left = self.left()?;
        if self.qmp.is_none() {
            self.qmp = Some(Qmp::connect(&self.paths.qmp, left)?);
        }
        let q = self.qmp.as_mut().expect("just set");
        q.set_timeout(left);
        Ok(q)
    }

    fn make(&mut self, req: &CreateRequest, ready: &Ready) -> Result<Value> {
        let r = &ready.record;
        let new = store::Staging::new(req.repo, store::What::Snapshot, &r.instance)?;
        self.op.partial = Some(new.dir.clone());
        {
            // Checked and claimed at once, as a restore does.
            let _claiming = session::StartLock::acquire()?;
            (self.op.state_bytes, self.op.copy_bytes) = self.space(&session::state_root(req.repo), ready, &new.dir)?;
            self.phase("baseline")?;
        }
        self.leftovers(ready)?;
        let looked = self.baseline(r);
        let status = self.qmp()?.execute("query-status", None)?;
        let was_running = status["running"] == true;
        if !was_running && status["status"] != "paused" {
            return Err(Error::conflict(
                "guest_not_running",
                format!("the guest is {}, not running", status["status"]),
            ));
        }
        self.op.was_running = Some(was_running);

        self.phase("saving")?;
        let paused = Instant::now();
        let tag = self.op.tag.clone();
        let q = self.qmp()?;
        q.execute("stop", None)?;
        let said = q.hmp(&format!("savevm {tag}"))?;
        if !said.is_empty() {
            return Err(Error::new(
                Status::GuestFailure,
                "snapshot_failed",
                format!("QEMU did not save the state: {said}"),
            ));
        }
        // Stopping a stopped guest flushes every image, and with it the
        // metadata qcow2 keeps in memory. The copy reads the files behind
        // QEMU's back.
        q.execute("stop", None)?;
        let save_ms = paused.elapsed().as_millis() as u64;

        self.phase("copying")?;
        let deadline = self.deadline;
        let dir = self.paths.dir.clone();
        let over = move || {
            Instant::now() >= deadline || session::read_record(&dir).is_ok_and(|r| r.stop_requested_at.is_some())
        };
        let copied = store::copy_files(&ready.files, &new.dir, &over).map_err(|e| match e.code.as_str() {
            "cancelled" => self.left().err().unwrap_or_else(|| self.gone()),
            _ => e,
        })?;
        let status = self.qmp()?.execute("query-status", None)?;
        if status["running"] == true {
            return Err(Error::new(
                Status::GuestFailure,
                "snapshot_failed",
                "the guest was resumed by something else while its disks were copied",
            ));
        }

        self.phase("resuming")?;
        let q = self.qmp()?;
        let said = q.hmp(&format!("delvm {tag}"))?;
        if !said.is_empty() {
            return Err(Error::new(
                Status::GuestFailure,
                "snapshot_failed",
                format!("QEMU did not drop the state again: {said}"),
            ));
        }
        if was_running {
            q.execute("cont", None)?;
        }
        let paused_ms = paused.elapsed().as_millis() as u64;
        self.qmp = None;

        self.phase("verifying")?;
        let (baseline, problem) = match looked {
            Ok(b) => match guest::baseline_moved(r, &b, self.deadline) {
                Ok(None) => (Some(b), None),
                Ok(Some(why)) => (None, Some(format!("it changed while the snapshot was made: {why}"))),
                Err(e) => (None, Some(format!("it could not be confirmed: {}", e.message))),
            },
            Err(e) => (None, Some(e.message)),
        };
        let mut disks = Vec::new();
        for (role, file) in r
            .disks
            .iter()
            .flat_map(overlays)
            .map(|f| (&f.role, new.dir.join(f.path.file_name().unwrap_or_default())))
        {
            self.goes_on()?;
            store::check_copy(&ready.qemu_img, &file, Some(&tag))?;
            disks.push(store::stored_disk(role, &file)?);
        }
        let first = disks.first().map(|d: &store::StoredDisk| new.dir.join(&d.file));
        let vm_state_bytes = first.map_or(Ok(0), |f| store::vm_state_bytes(&ready.qemu_img, &f, &tag))?;
        let now = compat_record::base_of(&r.launch, r.summary["build_id"].as_str())?;
        let differs = ready.base.differences(&now);
        if !differs.is_empty() {
            return Err(Error::conflict(
                "base_changed",
                format!(
                    "the instance's images changed while the snapshot was made: {}",
                    compat_record::describe(&differs)
                ),
            )
            .with_details(json!({ "mismatches": differs })));
        }
        // Held until it is published, when a start that would write to one finds
        // the snapshot on it.
        let _drives = session::drives_unchanged(r)?;
        let file = store::SnapshotFile {
            name: req.name.into(),
            instance: r.instance.clone(),
            created_at: session::now(),
            tag: tag.clone(),
            vm_state_bytes,
            origin: store::SnapshotOrigin {
                session: r.id.clone(),
                layer: r.disks.as_ref().and_then(|d| d.layer.clone()),
                restored_from: r.restore.as_ref().map(|v| v.snapshot.clone()),
                launched_with: store::LaunchedWith {
                    display: r.options.display.clone(),
                    gl: r.options.gl,
                    profile: r.options.profile.clone(),
                    audio_backend: r.options.audio_backend.clone(),
                    env: environment(&r.launch),
                    network: network_of(&r.launch)?,
                    ..Default::default()
                },
                ..Default::default()
            },
            channel: r.channel().to_string(),
            console: store::Console {
                prompt_seen: guest::prompt_shown(r),
                ..Default::default()
            },
            nic: r.access.as_ref().and_then(|a| a.nic.clone()),
            base: ready.base.clone(),
            disks,
            drives: r.drives.iter().map(session::SessionDrive::stored).collect(),
            compat: ready.compat.clone(),
            baseline,
            baseline_problem: problem,
            timing: store::Timing {
                paused_ms,
                save_ms,
                copy_ms: copied.ms,
                copy_method: copied.method.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        file.write(&new.dir)?;
        // Asked last, after the wait for the parent's lock: what is published
        // was made in time, for a session nobody had stopped.
        let (dir, _lock) = new.publish_if(req.name, || self.goes_on())?;
        // It exists now, whatever happens to the record.
        let _ = session::update(&self.paths, |r| {
            if r.operation.as_ref().is_some_and(|o| o.tag == tag) {
                r.operation = None;
            }
            r.snapshots.push(SnapshotMade {
                name: req.name.into(),
                at: session::now(),
            });
            r.event(format!("snapshot {} made, paused for {paused_ms} ms", req.name));
        });
        let mut v = json!(store::snapshot_report(req.repo, &r.instance, req.name, None)?);
        v["session"] = json!(r.id);
        v["directory"] = json!(dir);
        Ok(v)
    }

    /// Refuse before the pause what would run the disk full during it.
    /// Returns what the state and the copy may take.
    fn space(&self, state_root: &std::path::Path, ready: &Ready, to: &std::path::Path) -> Result<(u64, u64)> {
        let short = |needed: u64, available: u64, path: &std::path::Path| {
            Error::conflict(
                "insufficient_space",
                format!(
                    "a snapshot of session {} can need {} and {} has {} free",
                    ready.record.id,
                    store::human_bytes(needed),
                    path.display(),
                    store::human_bytes(available)
                ),
            )
            .with_details(json!({ "needed_bytes": needed, "available_bytes": available, "path": path }))
        };
        // The state goes into the session's overlays first, whatever filesystem
        // the copy goes to, and is in both at once.
        let same = store::same_filesystem(&ready.dir, to);
        let own = store::free_bytes(&ready.dir)?.saturating_sub(store::reserved_bytes(state_root, &ready.dir));
        if own < ready.state_bytes + store::MARGIN {
            return Err(short(ready.state_bytes + store::MARGIN, own, &ready.dir));
        }
        let reflink = store::has_reflink(&ready.dir, to);
        let plan = store::plan_copy(
            &ready.files,
            to,
            if reflink { 0 } else { ready.state_bytes },
            store::reserved_bytes(state_root, to) + if same { ready.state_bytes } else { 0 },
        )?;
        if !plan.fits {
            return Err(short(
                plan.needed_bytes + if same { ready.state_bytes } else { 0 },
                plan.available_bytes + if same { ready.state_bytes } else { 0 },
                to,
            ));
        }
        Ok((ready.state_bytes, plan.needed_bytes))
    }

    /// Take the state of an earlier snapshot out of the overlays, where an undo
    /// could not: this one would be copied with both, and refused for it.
    fn leftovers(&mut self, ready: &Ready) -> Result<()> {
        let Some(old) = &ready.record.interrupted else {
            return Ok(());
        };
        if let Some(said) = drop_state(self.qmp()?, &old.tag)? {
            return Err(Error::new(
                Status::GuestFailure,
                "snapshot_failed",
                format!("QEMU cannot drop what snapshot {} left in the disks: {said}", old.name),
            ));
        }
        session::update(&self.paths, |r| r.interrupted = None).map(|_| ())
    }

    fn baseline(&self, r: &Record) -> Result<Baseline> {
        if r.access.is_none() {
            return Err(Error::conflict(
                "access_not_prepared",
                "access was not prepared when the snapshot was made",
            ));
        }
        guest::take_baseline(r, LOOK_GAP, self.deadline)
    }

    fn gone(&self) -> Error {
        session::read_record(&self.paths.dir).map_or_else(|e| e, |r| ended(&r))
    }

    /// Put the guest back as it was, or leave it to the supervisor.
    fn failed(&mut self, e: Error) -> Error {
        // Every QMP reply may be late by now. What is asked below must not take
        // one for its own, so on a new connection.
        self.qmp = None;
        let done = undo(&self.paths, &self.op);
        if !done {
            let tag = self.op.tag.clone();
            let _ = session::update(&self.paths, |r| {
                if let Some(o) = r.operation.as_mut().filter(|o| o.tag == tag) {
                    o.abandoned = true;
                }
            });
        }
        let session = self
            .paths
            .dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let now = session::read_record(&self.paths.dir).ok();
        if let Some(r) = &now
            && (r.state != SessionState::Running || r.stop_requested_at.is_some())
        {
            return ended(r);
        }
        let e = match e.code.as_str() {
            "qmp_timeout" | "snapshot_timeout" => Error::timeout(
                "snapshot_timeout",
                format!("{}; the supervisor resumes the guest and nothing was kept", e.message),
            ),
            "qmp_unavailable" | "qmp_error" | "copy_failed" => {
                Error::new(Status::GuestFailure, "snapshot_failed", e.message).with_details(json!({ "cause": e.code }))
            }
            _ => e,
        };
        if e.details.is_none() {
            e.with_details(json!({ "session": session, "phase": self.op.phase }))
        } else {
            e
        }
    }
}

fn ended(r: &Record) -> Error {
    Error::new(
        Status::GuestFailure,
        "session_ended",
        format!(
            "session {} was stopped while its snapshot was being made; nothing was kept",
            r.id
        ),
    )
    .with_details(json!({ "session": r.id, "failure": r.failure }))
}

/// The launcher settings that came from the caller's environment, for a restore
/// to be given again. The session's own are made anew each time.
fn environment(launch: &Value) -> std::collections::BTreeMap<String, String> {
    launch["inputs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| v["source"] == "environment")
        .filter_map(|(k, v)| Some((k.clone(), v["value"].as_str()?.to_string())))
        .collect()
}

/// The network the session's plan had, whose command line was held to QEMU's.
/// None from before there was one to choose, which is the default.
fn network_of(launch: &Value) -> Result<Option<Recorded>> {
    if launch["network"].is_null() {
        return Ok(None);
    }
    let n: Network = serde_json::from_value(launch["network"].clone())
        .map_err(|e| Error::internal("record_unreadable", format!("the session's network: {e}")))?;
    Ok(Some(Recorded::from(&n)))
}

/// Delete a saved state from the overlays, and return what QEMU says if it is
/// still there. One that savevm never got to is not there to delete.
fn drop_state(q: &mut Qmp, tag: &str) -> Result<Option<String>> {
    let said = q.hmp(&format!("delvm {tag}"))?;
    if said.is_empty() || !q.hmp("info snapshots")?.contains(tag) {
        return Ok(None);
    }
    Ok(Some(said))
}

/// Undo a snapshot in the making: the partial directory away, the state out of
/// the overlays, the guest running if it was. In that order, since a full disk
/// is a likely reason to be here: QEMU needs a little space to delete the state,
/// and a guest resumed onto a full disk is stopped again by its first write. A
/// state QEMU will not delete is left to the next snapshot or start of the
/// layer, and does not keep the guest paused. True once the operation is cleared; false to try again,
/// which the supervisor does while QEMU is still busy saving.
pub fn undo(paths: &Paths, op: &Operation) -> bool {
    let fail = |what: &str, e: &Error| {
        session::log(paths, &format!("undoing snapshot {}: {what}: {}", op.name, e.message));
        false
    };
    if published(op) {
        // Its maker died with only the record left to write, the guest running.
        return session::update(paths, |r| {
            if r.operation.as_ref().is_some_and(|o| o.tag == op.tag) {
                made(r, op);
            }
        })
        .is_ok();
    }
    remove_partial(op);
    let mut left = false;
    if let Some(running) = op.was_running {
        let mut q = match Qmp::connect(&paths.qmp, Duration::from_secs(2)) {
            Ok(q) => q,
            Err(e) => return fail("QMP", &e),
        };
        match drop_state(&mut q, &op.tag) {
            Ok(None) => {}
            Ok(Some(said)) => {
                left = true;
                session::log(paths, &format!("undoing snapshot {}: delvm: {said}", op.name));
            }
            Err(e) => return fail("delvm", &e),
        }
        if running && let Err(e) = q.execute("cont", None) {
            return fail("cont", &e);
        }
    }
    session::update(paths, |r| {
        if r.operation.as_ref().is_some_and(|o| o.tag == op.tag) {
            let op = r.operation.take();
            if left {
                r.interrupted = op.clone();
            }
            let name = op.map(|o| o.name).unwrap_or_default();
            r.event(format!(
                "snapshot {name} was not made; undone{}",
                if left { ", but for its state in the disks" } else { "" }
            ));
        }
    })
    .is_ok()
}

/// Whether the snapshot has its name already. The partial directory's parent is
/// where it would be.
fn published(op: &Operation) -> bool {
    op.partial
        .as_ref()
        .and_then(|p| store::SnapshotFile::read(&p.with_file_name(&op.name)).ok())
        .is_some_and(|f| f.tag == op.tag)
}

fn made(r: &mut Record, op: &Operation) {
    r.operation = None;
    r.snapshots.push(SnapshotMade {
        name: op.name.clone(),
        at: session::now(),
    });
    r.event(format!("snapshot {} made", op.name));
}

fn remove_partial(op: &Operation) {
    // Only ever an unpublished one: a name from a record is not trusted further.
    if let Some(p) = &op.partial
        && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".new-"))
        && let Ok(lock) = store::lock_dir(p, true)
    {
        let _ = store::delete_locked(p, lock);
    }
}
