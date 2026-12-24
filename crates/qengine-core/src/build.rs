//! Builds: new_instance.sh run as a detached, recoverable job, found again by ID.
//!
//! `start` takes the instance's `.run.lock`, the lock sessions and run_instance.sh
//! take, so a build never runs while the instance is in use or is being built
//! already, writes a record in build/builds/ID and starts a supervisor in its own
//! process session. The supervisor runs new_instance.sh with the job's ID and
//! directory in its environment and the lock's descriptor, so the script joins
//! this job rather than starting one, and new_instance.sh stays the only place
//! that decides how an instance is built.
//!
//! What the build allocates is recorded by the scripts themselves as it happens,
//! in the job directory: events.jsonl (phases, pinned images, containers, the
//! privileged container's loop device and mount) and a cidfile per container,
//! written by Docker the moment the container exists. `inspect` reads them back.
//! Cancelling sends new_instance.sh SIGTERM, and its handler kills its own
//! process tree and runs cancel_build.sh, which removes this build's containers
//! and loop devices and nothing else's. The supervisor runs cancel_build.sh again
//! once new_instance.sh has exited, whatever the outcome, and records what it
//! found, so every finished build says whether anything of it is left.

use crate::envfile::EnvFile;
use crate::error::{Error, Result, Status};
use crate::instance::{self, Repo};
use crate::process::{self, ProcId};
use crate::profile;
use crate::restore::LockMode;
use crate::session::{self, InstanceLock};
use crate::store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const RECORD_VERSION: u32 = 1;

/// How long the supervisor gives new_instance.sh to clean up after SIGTERM
/// before it kills the whole process group.
const CANCEL_GRACE: Duration = Duration::from_secs(90);
/// How long cancel_build.sh may take. It removes containers, then checks for
/// loop devices from a container of its own.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildState {
    Starting,
    Running,
    /// A cancel was asked for and new_instance.sh has not exited yet.
    Cancelling,
    Succeeded,
    Failed,
    Cancelled,
    /// Neither the supervisor nor new_instance.sh is alive and nothing recorded
    /// how the build ended.
    Lost,
}

impl BuildState {
    pub fn terminal(self) -> bool {
        matches!(
            self,
            BuildState::Succeeded | BuildState::Failed | BuildState::Cancelled | BuildState::Lost
        )
    }
}

/// What to build: new_instance.sh's options, kept so a build can be read back
/// and repeated.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildRequest {
    pub firmware: PathBuf,
    pub device: Option<String>,
    pub size: Option<u64>,
    pub product_code: Option<String>,
    pub audio_card_name: Option<String>,
    /// Some(true) for --montero, Some(false) for --no-montero.
    pub montero: Option<bool>,
    /// --montero-auto: back to the profile's default.
    #[serde(default)]
    pub montero_auto: bool,
    /// --profile.
    #[serde(default)]
    pub profile: Option<String>,
    /// --mods, a ci build's mods; Some("") for none.
    #[serde(default)]
    pub mods: Option<String>,
    /// --overlay, made absolute.
    #[serde(default)]
    pub overlay: Option<PathBuf>,
    #[serde(default)]
    pub no_overlay: bool,
    /// --preload-owner: qengine, or launcher for a firmware whose own launcher
    /// sets Engine's LD_PRELOAD.
    #[serde(default)]
    pub preload_owner: Option<String>,
    /// Some(true) for --internal-drive, Some(false) for --no-internal-drive.
    #[serde(default)]
    pub internal_drive: Option<bool>,
    pub binwalk: bool,
    pub force: bool,
    /// --remove-dependents: delete layers and snapshots over an image the build
    /// replaces.
    #[serde(default)]
    pub remove_dependents: bool,
}

impl BuildRequest {
    /// new_instance.sh's arguments for this request.
    pub fn args(&self, name: &str) -> Vec<String> {
        let mut a = vec!["--name".to_string(), name.to_string()];
        a.push("--firmware".into());
        a.push(self.firmware.display().to_string());
        let mut opt = |k: &str, v: &Option<String>| {
            if let Some(v) = v {
                a.push(k.into());
                a.push(v.clone());
            }
        };
        opt("--device", &self.device);
        opt("--size", &self.size.map(|s| s.to_string()));
        opt("--product-code", &self.product_code);
        opt("--audio-card-name", &self.audio_card_name);
        opt("--profile", &self.profile);
        match self.montero {
            Some(true) => a.push("--montero".into()),
            Some(false) => a.push("--no-montero".into()),
            None => {}
        }
        if self.montero_auto {
            a.push("--montero-auto".into());
        }
        if let Some(m) = &self.mods {
            a.push("--mods".into());
            a.push(m.clone());
        }
        if let Some(o) = &self.overlay {
            a.push("--overlay".into());
            a.push(o.display().to_string());
        }
        if self.no_overlay {
            a.push("--no-overlay".into());
        }
        if let Some(o) = &self.preload_owner {
            a.push("--preload-owner".into());
            a.push(o.clone());
        }
        match self.internal_drive {
            Some(true) => a.push("--internal-drive".into()),
            Some(false) => a.push("--no-internal-drive".into()),
            None => {}
        }
        if self.binwalk {
            a.push("--binwalk".into());
        }
        if self.force {
            a.push("--force".into());
        }
        if self.remove_dependents {
            a.push("--remove-dependents".into());
        }
        a
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Paths {
    /// The job directory, QENGINE_BUILD_DIR to the scripts.
    pub dir: PathBuf,
    pub record: PathBuf,
    pub lock: PathBuf,
    /// new_instance.sh's stdout and stderr.
    pub log: PathBuf,
    pub supervisor_log: PathBuf,
    /// Phases and resources, appended by the scripts.
    pub events: PathBuf,
    /// The build's temporary files, the rootfs being built among them. Removed
    /// after a build that succeeded, kept after one that failed.
    pub work: PathBuf,
    /// A cidfile per container the build started.
    pub containers: PathBuf,
}

impl Paths {
    fn new(dir: PathBuf) -> Paths {
        Paths {
            record: dir.join("build.json"),
            lock: dir.join("record.lock"),
            log: dir.join("build.log"),
            supervisor_log: dir.join("supervisor.log"),
            events: dir.join("events.jsonl"),
            work: dir.join("work"),
            containers: dir.join("containers"),
            dir,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub record_version: u32,
    pub id: String,
    pub instance: String,
    pub instance_dir: PathBuf,
    pub repo_root: PathBuf,
    pub state: BuildState,
    pub created_at: String,
    pub updated_at: String,
    pub host: Value,
    pub request: BuildRequest,
    /// What the supervisor runs: new_instance.sh and its arguments.
    pub argv: Vec<String>,
    /// Whether this build made the instance directory, which goes again if the
    /// build ends without putting anything in it.
    pub instance_created: bool,
    pub paths: Paths,
    pub supervisor: Option<ProcId>,
    /// new_instance.sh, leader of its own process group.
    pub builder: Option<ProcId>,
    pub cancel_requested_at: Option<String>,
    pub exit: Option<BuildExit>,
    pub failure: Option<session::Failure>,
    /// cancel_build.sh's report once the build ended: what it removed and what
    /// it found still there.
    pub cleanup: Option<Value>,
    pub events: Vec<session::Event>,
}

impl Record {
    fn event(&mut self, what: impl Into<String>) {
        if self.events.len() >= 64 {
            self.events.remove(1);
        }
        self.events.push(session::Event {
            at: session::now(),
            what: what.into(),
        });
    }

    fn cleanup_ok(&self) -> bool {
        self.cleanup.as_ref().is_some_and(|c| c["ok"] == true)
    }
}

/// Where build records live: build/builds in the checkout, beside
/// build/instances, so a finished rootfs is renamed into its instance rather
/// than copied.
pub fn builds_root(repo: &Repo) -> PathBuf {
    repo.root.join("build/builds")
}

fn new_instance(repo: &Repo) -> PathBuf {
    repo.root.join("scripts/build_scripts/new_instance.sh")
}

fn cancel_script(repo: &Repo) -> PathBuf {
    repo.root.join("scripts/build_scripts/cancel_build.sh")
}

fn check_id(id: &str) -> Result<()> {
    session::check_id(id).map_err(|_| Error::invalid("invalid_build_id", format!("'{id}' is not a build ID")))
}

/// Read a build record. As for sessions, paths come from where the record was
/// found, not from the file.
pub fn read_record(dir: &Path) -> Result<Record> {
    let path = dir.join("build.json");
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::invalid("build_not_found", format!("no build record at {}", path.display()))
        } else {
            Error::io("reading", &path, e)
        }
    })?;
    let mut r: Record = serde_json::from_slice(&bytes)
        .map_err(|e| Error::internal("build_record_invalid", format!("{}: {e}", path.display())))?;
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if r.id != dir_name || check_id(&r.id).is_err() || instance::check_name(&r.instance).is_err() {
        return Err(Error::internal(
            "build_record_invalid",
            format!("{} does not belong to build {dir_name}", path.display()),
        ));
    }
    r.paths = Paths::new(dir.to_path_buf());
    Ok(r)
}

/// Read, change and rewrite a record under its lock.
pub fn update(paths: &Paths, f: impl FnOnce(&mut Record)) -> Result<Record> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&paths.lock)
        .map_err(|e| Error::io("opening", &paths.lock, e))?;
    session::flock(&lock, libc::LOCK_EX).map_err(|e| Error::io("locking", &paths.lock, e))?;
    let mut r = read_record(&paths.dir)?;
    f(&mut r);
    r.updated_at = session::now();
    session::write_atomic(
        &paths.record,
        &serde_json::to_vec_pretty(&r).expect("records serialize"),
    )?;
    Ok(r)
}

pub fn list_records(repo: &Repo) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(builds_root(repo)) else {
        return Vec::new();
    };
    let mut out: Vec<Record> = entries
        .filter_map(|e| e.ok())
        .filter(|e| check_id(&e.file_name().to_string_lossy()).is_ok())
        .filter_map(|e| read_record(&e.path()).ok())
        .collect();
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    out
}

pub fn find(repo: &Repo, id: &str) -> Result<Record> {
    check_id(id)?;
    read_record(&builds_root(repo).join(id)).map_err(|e| {
        if e.code == "build_not_found" {
            Error::invalid("build_not_found", format!("no build {id} on this host"))
        } else {
            e
        }
    })
}

/// Builds still alive for an instance, for naming what holds its lock.
pub fn active_for(repo: &Repo, instance_dir: &Path) -> Vec<String> {
    list_records(repo)
        .into_iter()
        .filter(|r| r.instance_dir == instance_dir && !effective_state(r).terminal())
        .map(|r| r.id)
        .collect()
}

fn pid_file(r: &Record) -> Option<i32> {
    fs::read_to_string(r.paths.dir.join("builder.pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// new_instance.sh's identity: as the supervisor recorded it, or, if the
/// supervisor died between starting it and recording it, from the PID the
/// child wrote before exec. That PID is accepted only while the process runs
/// new_instance.sh for this instance and no later build of it claims the same
/// PID, as a later build reusing the number would.
pub fn builder_of(r: &Record) -> Option<ProcId> {
    if r.builder.is_some() {
        return r.builder.clone();
    }
    let pid = pid_file(r)?;
    let argv = process::argv(pid)?;
    let script = r.argv.first()?;
    if !argv.iter().any(|a| a == script) || !argv.windows(2).any(|w| w[0] == "--name" && w[1] == r.instance) {
        return None;
    }
    let repo = Repo {
        root: r.repo_root.clone(),
    };
    let claimed = list_records(&repo).iter().any(|o| {
        o.id != r.id
            && o.created_at > r.created_at
            && (o.builder.as_ref().is_some_and(|b| b.pid == pid) || pid_file(o) == Some(pid))
    });
    if claimed { None } else { process::identify(pid) }
}

fn builder_alive(r: &Record) -> bool {
    builder_of(r).is_some_and(|b| process::alive(&b))
}

pub fn effective_state(r: &Record) -> BuildState {
    if r.state.terminal() {
        return r.state;
    }
    let alive = r.supervisor.as_ref().is_some_and(process::alive) || builder_alive(r);
    if alive || (r.supervisor.is_none() && session::age_secs(&r.updated_at) < 10) {
        r.state
    } else {
        BuildState::Lost
    }
}

fn log(paths: &Paths, msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.supervisor_log)
    {
        let _ = writeln!(f, "{} {msg}", session::now());
    }
}

/// SIGKILL to a process group, if it has any process in it. Only for a group
/// whose number cannot have been reused: one whose leader is this process's
/// unreaped or just-reaped child, or whose leader is alive and checked by PID
/// and start time (kill_builder). A group number alone, from a stale record,
/// can name an unrelated group after the leader exits or after a reboot.
fn kill_group(pgid: i32) -> bool {
    // SAFETY: killpg with signal 0 only checks; a group that exists cannot have
    // had its number reused for another, so the second call reaches this build.
    unsafe { pgid > 1 && libc::killpg(pgid, 0) == 0 && libc::killpg(pgid, libc::SIGKILL) == 0 }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks for the group's existence.
    pgid > 1 && unsafe { libc::killpg(pgid, 0) == 0 }
}

/// Kill the builder's group while its leader is still the recorded
/// new_instance.sh, and wait for the leader to go. Processes it started that
/// outlived it are left; their containers go with cancel_build.sh.
fn kill_builder(r: &Record) -> bool {
    let Some(b) = builder_of(r).filter(process::alive) else {
        return false;
    };
    kill_group(b.pid);
    let until = Instant::now() + Duration::from_secs(5);
    while process::alive(&b) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// The inputs `start` takes besides the request.
pub struct StartRequest<'a> {
    pub repo: &'a Repo,
    pub instance: &'a str,
    pub request: BuildRequest,
    /// The qengine binary, run again as the supervisor.
    pub program: PathBuf,
    /// How long this call waits for new_instance.sh to be running.
    pub wait: Duration,
}

/// Checks a request's paths and makes them absolute, since new_instance.sh
/// runs from the checkout and a supervisor from wherever it was started.
fn prepare(repo: &Repo, instance: &str, mut request: BuildRequest) -> Result<(BuildRequest, PathBuf)> {
    instance::check_name(instance)?;
    if !request.firmware.is_file() {
        return Err(Error::invalid(
            "firmware_not_found",
            format!("firmware {} is not a file", request.firmware.display()),
        ));
    }
    request.firmware = std::path::absolute(&request.firmware).unwrap_or(request.firmware);
    if let Some(o) = request.overlay.take() {
        if !o.is_dir() {
            return Err(Error::invalid(
                "overlay_not_found",
                format!("overlay {} is not a directory", o.display()),
            ));
        }
        request.overlay = Some(std::path::absolute(&o).unwrap_or(o));
    }
    if let Some(p) = &request.profile
        && !profile::BUILD_PROFILES.contains(&p.as_str())
    {
        let hint = if profile::RUNTIME_PROFILES.contains(&p.as_str()) {
            "; it is a launch profile, which `qengine start --profile` takes"
        } else {
            ""
        };
        return Err(Error::invalid(
            "unknown_profile",
            format!(
                "--profile must be one of {} (got '{p}'){hint}",
                profile::BUILD_PROFILES.join(", ")
            ),
        ));
    }
    let script = new_instance(repo);
    if !script.is_file() {
        return Err(Error::invalid(
            "repo_incomplete",
            format!("{} is missing", script.display()),
        ));
    }
    Ok((request, script))
}

/// The build plan new_instance.sh would follow, from `new_instance.sh
/// --dry-run`, which locks nothing and writes nothing in the instance. It may
/// extract the firmware to look at, when the rootfs would be rebuilt.
pub fn plan(repo: &Repo, instance: &str, request: BuildRequest) -> Result<Value> {
    let (request, script) = prepare(repo, instance, request)?;
    let out = Command::new(&script)
        .args(request.args(instance))
        .arg("--dry-run")
        .current_dir(&repo.root)
        .env_remove("QENGINE_BUILD_ID")
        .env_remove("QENGINE_BUILD_DIR")
        .env_remove("QENGINE_BUILD_LOCK_FD")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::internal("spawn_failed", format!("{}: {e}", script.display())))?;
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let log: Vec<&str> = stderr.lines().collect();
    let tail = log[log.len().saturating_sub(20)..].join("\n");
    let text = String::from_utf8_lossy(&out.stdout);
    let file = if text.trim().is_empty() {
        None
    } else {
        Some(EnvFile::parse(&text).map_err(|e| {
            Error::internal(
                "plan_unreadable",
                format!("new_instance.sh --dry-run printed no plan: {e:?}"),
            )
        })?)
    };
    if let Some(e) = file.as_ref().and_then(profile::rejection) {
        return Err(e);
    }
    let Some(file) = file.filter(|_| out.status.success()) else {
        let line = log
            .iter()
            .rev()
            .find(|l| l.starts_with("ERROR"))
            .or(log.last())
            .map(|l| l.to_string())
            .unwrap_or_else(|| format!("new_instance.sh --dry-run exited with {}", out.status));
        return Err(Error::invalid("build_plan_failed", line).with_details(json!({ "log_tail": tail })));
    };
    let mut v = profile::report(&file, profile::Origin::Plan);
    v["instance"] = json!(instance);
    v["argv"] = json!(request.args(instance));
    Ok(v)
}

/// Whether a build of this instance makes an image anew: the rootfs, or a
/// writable disk somebody deleted. new_instance.sh decides the same under the
/// instance's lock and refuses for itself; asked here first, so the caller
/// learns at once and not from a failed build.
fn replaces_a_disk(dir: &Path, force: bool) -> bool {
    let env = fs::read_to_string(dir.join("instance.env")).ok();
    let env = env.and_then(|t| EnvFile::parse(&t).ok());
    let gone = |key: &str| {
        env.as_ref()
            .and_then(|e| e.get(key))
            .is_some_and(|p| !p.is_empty() && !Path::new(p).exists())
    };
    force
        || !dir.join("rootfs.img").exists()
        || !dir.join(".rootfs.complete").exists()
        || gone("DATA_IMG")
        || gone("SD_IMG")
}

pub fn start(req: StartRequest) -> Result<Record> {
    let (request, script) = prepare(req.repo, req.instance, req.request)?;

    let instance_dir = req.repo.instances_dir().join(req.instance);
    if !request.remove_dependents && replaces_a_disk(&instance_dir, request.force) {
        store::dependents(req.repo, req.instance, None)?.refuse(
            req.instance,
            "the build would replace an image under them; pass --remove-dependents to delete them",
        )?;
    }
    let created = !instance_dir.exists();
    fs::create_dir_all(&instance_dir).map_err(|e| Error::io("creating", &instance_dir, e))?;
    let lock = InstanceLock::acquire(&instance_dir, LockMode::Exclusive).map_err(|e| {
        if e.code != "instance_busy" {
            return e;
        }
        // As for sessions: a start that won the lock a moment ago writes its
        // record just after, so give it that moment to be named.
        let until = Instant::now() + Duration::from_secs(1);
        let state = session::state_root(req.repo);
        let mut sessions = session::active_for(&state, &instance_dir);
        let mut builds = active_for(req.repo, &instance_dir);
        while sessions.is_empty() && builds.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            sessions = session::active_for(&state, &instance_dir);
            builds = active_for(req.repo, &instance_dir);
        }
        e.with_details(json!({ "sessions": sessions, "builds": builds }))
    })?;

    let id = session::new_id()?;
    let root = builds_root(req.repo);
    let paths = Paths::new(root.join(&id));
    session::private_dir(&root)?;
    session::private_dir(&paths.dir)?;
    for d in [&paths.work, &paths.containers] {
        fs::create_dir_all(d).map_err(|e| Error::io("creating", d, e))?;
    }
    fs::write(paths.dir.join("id"), format!("{id}\n")).map_err(|e| Error::io("writing", &paths.dir, e))?;

    let mut argv = vec![script.display().to_string()];
    argv.extend(request.args(req.instance));
    let now = session::now();
    let mut record = Record {
        record_version: RECORD_VERSION,
        id: id.clone(),
        instance: req.instance.to_string(),
        instance_dir: instance_dir.clone(),
        repo_root: req.repo.root.clone(),
        state: BuildState::Starting,
        created_at: now.clone(),
        updated_at: now,
        host: json!({ "hostname": session::hostname() }),
        request,
        argv,
        instance_created: created,
        paths: paths.clone(),
        supervisor: None,
        builder: None,
        cancel_requested_at: None,
        exit: None,
        failure: None,
        cleanup: None,
        events: Vec::new(),
    };
    record.event(format!("created; lock {}", lock.path.display()));
    session::write_atomic(
        &paths.record,
        &serde_json::to_vec_pretty(&record).expect("records serialize"),
    )?;

    let fd = lock.into_raw_fd();
    let mut cmd = Command::new(&req.program);
    cmd.arg("--root")
        .arg(&req.repo.root)
        .arg("__build-supervise")
        .arg(&id)
        .env("QENGINE_LOCK_FD", fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Keep the lock across exec, into the supervisor and new_instance.sh.
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    // SAFETY: the descriptor came from into_raw_fd above; the supervisor has its own.
    unsafe { libc::close(fd) };
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let r = update(&paths, |r| {
                r.state = BuildState::Failed;
                r.failure = Some(session::Failure {
                    code: "supervisor_spawn_failed".into(),
                    message: e.to_string(),
                });
            })?;
            return Err(
                Error::internal("supervisor_spawn_failed", e.to_string()).with_details(json!({ "build": r.id }))
            );
        }
    };

    let deadline = Instant::now() + req.wait;
    loop {
        let r = read_record(&paths.dir)?;
        if r.state != BuildState::Starting {
            let _ = child.try_wait();
            return Ok(r);
        }
        if let Ok(Some(status)) = child.try_wait() {
            // A supervisor that died after starting new_instance.sh leaves a
            // build running; it is not a failure, and cancel and prune can
            // still reach it by its PID file.
            let found = builder_of(&r).filter(process::alive);
            let r = update(&paths, |r| {
                if let Some(b) = &found
                    && r.state == BuildState::Starting
                {
                    r.builder = Some(b.clone());
                    r.state = BuildState::Running;
                    r.event(format!(
                        "supervisor exited ({status}); new_instance.sh {} runs on",
                        b.pid
                    ));
                    return;
                }
                if r.state == BuildState::Starting {
                    r.state = BuildState::Failed;
                    r.failure = Some(session::Failure {
                        code: "supervisor_died".into(),
                        message: format!(
                            "the supervisor exited ({status}) before starting new_instance.sh; see {}",
                            paths.supervisor_log.display()
                        ),
                    });
                }
            })?;
            return Ok(r);
        }
        if Instant::now() >= deadline {
            return Ok(r);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The last line of the build log that says what went wrong: the last ERROR
/// line, else the last line.
fn failure_line(log: &Path) -> String {
    let mut text = String::new();
    if let Ok(mut f) = fs::File::open(log) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(len.saturating_sub(16384)));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        text = String::from_utf8_lossy(&buf).into_owned();
    }
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines
        .iter()
        .rev()
        .find(|l| l.starts_with("ERROR") || l.starts_with("FAILED"))
        .or_else(|| lines.iter().rev().find(|l| !l.starts_with("---")))
        .map(|l| l.to_string())
        .unwrap_or_else(|| "new_instance.sh failed".into())
}

/// Run cancel_build.sh on a build directory and return its report.
fn run_cleanup(repo: &Repo, paths: &Paths) -> Value {
    if !paths.dir.join("id").is_file() {
        return json!({ "ok": true, "skipped": "no job directory" });
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.supervisor_log)
        .ok();
    let mut cmd = Command::new("/bin/bash");
    cmd.arg(cancel_script(repo))
        .arg(&paths.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(out.map(Stdio::from).unwrap_or(Stdio::null()));
    // Its own group, so a timeout can take its docker clients with it.
    // SAFETY: setpgid between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return json!({ "ok": false, "error": format!("cancel_build.sh: {e}") }),
    };
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                kill_group(child.id() as i32);
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = reader.join().unwrap_or_default();
    let report = text
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .unwrap_or_else(|| json!({ "ok": false, "error": "cancel_build.sh printed no report" }));
    match status {
        Some(_) => report,
        None => json!({ "ok": false, "error": "cancel_build.sh timed out", "partial": report }),
    }
}

/// Remove an instance directory this build made, if the build left nothing in
/// it but the lock. Only under the lock: the supervisor holds it already, and
/// anyone else takes it here, so a build or session that has since started on
/// the same name keeps its directory.
fn remove_empty_instance(r: &Record, lock_held: bool) {
    if !r.instance_created || r.state == BuildState::Succeeded {
        return;
    }
    let _lock = if lock_held {
        None
    } else {
        match InstanceLock::acquire(&r.instance_dir, LockMode::Exclusive) {
            Ok(l) => Some(l),
            Err(_) => return,
        }
    };
    let Ok(entries) = fs::read_dir(&r.instance_dir) else {
        return;
    };
    let names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if names.iter().all(|n| n == ".run.lock") {
        let _ = fs::remove_file(r.instance_dir.join(".run.lock"));
        let _ = fs::remove_dir(&r.instance_dir);
    }
}

/// Settle a build whose new_instance.sh has exited, or that nothing is running
/// any more: run cancel_build.sh, record the outcome and what was left, and
/// remove the workspace of a build that succeeded or was cancelled cleanly.
fn finish(repo: &Repo, paths: &Paths, exit: Option<BuildExit>, lock_held: bool) -> Result<Record> {
    // Settling a build nothing reported the end of, from cancel or prune: look
    // again first, since the supervisor may have finished it meanwhile, and a
    // cleanup run against a live build would remove its containers.
    if exit.is_none() {
        let now = read_record(&paths.dir)?;
        if now.state.terminal() || now.supervisor.as_ref().is_some_and(process::alive) || builder_alive(&now) {
            return Ok(now);
        }
    }
    let cleanup = run_cleanup(repo, paths);
    let r = update(paths, |r| {
        // Ended by someone else meanwhile: theirs is the outcome; only the
        // cleanup report is added.
        if r.state.terminal() {
            if r.cleanup.is_none() {
                r.cleanup = Some(cleanup.clone());
            }
            return;
        }
        let cancelled = r.cancel_requested_at.is_some();
        let code = exit.as_ref().and_then(|e| e.code);
        r.state = match (code, cancelled) {
            (Some(0), _) => BuildState::Succeeded,
            (_, true) => BuildState::Cancelled,
            (None, false) if exit.is_some() => BuildState::Failed,
            (None, false) => BuildState::Lost,
            (Some(_), false) => BuildState::Failed,
        };
        match r.state {
            BuildState::Failed => {
                r.failure = Some(session::Failure {
                    code: "build_failed".into(),
                    message: failure_line(&r.paths.log),
                });
            }
            BuildState::Lost => {
                r.failure = Some(session::Failure {
                    code: "build_lost".into(),
                    message: "new_instance.sh and its supervisor are gone and nothing recorded how the build ended"
                        .into(),
                });
            }
            _ => {}
        }
        r.exit = exit.clone();
        r.cleanup = Some(cleanup.clone());
        r.event(format!("finished {:?}; cleanup ok {}", r.state, cleanup["ok"]));
    })?;
    // A failed build's workspace stays for a look. One with anything still
    // attached stays whatever happened.
    if r.cleanup_ok() && matches!(r.state, BuildState::Succeeded | BuildState::Cancelled) {
        let _ = fs::remove_dir_all(&paths.work);
    }
    remove_empty_instance(&r, lock_held);
    log(paths, &format!("finished {:?}", r.state));
    Ok(r)
}

pub fn supervise(repo: &Repo, id: &str) -> Result<()> {
    check_id(id)?;
    let record = read_record(&builds_root(repo).join(id))?;
    let paths = record.paths.clone();
    let lock_fd: Option<RawFd> = std::env::var("QENGINE_LOCK_FD").ok().and_then(|v| v.parse().ok());
    log(
        &paths,
        &format!(
            "supervisor {} for {} holding lock fd {lock_fd:?}",
            std::process::id(),
            record.instance
        ),
    );
    let lock_path = record.instance_dir.join(".run.lock");
    let lock_ok = lock_fd.is_some_and(|fd| {
        // SAFETY: fstat and flock on a descriptor number from the environment.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            let same = libc::fstat(fd, &mut st) == 0
                && fs::metadata(&lock_path).is_ok_and(|m| m.dev() == st.st_dev as u64 && m.ino() == st.st_ino as u64);
            same && libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0
        }
    });
    let me = process::identify(std::process::id() as i32);
    let r = update(&paths, |r| {
        r.supervisor = me.clone();
        r.event("supervisor started");
    })?;
    if !lock_ok || r.state.terminal() || r.builder.is_some() {
        update(&paths, |r| {
            if r.state.terminal() {
                return;
            }
            r.state = BuildState::Failed;
            r.failure = Some(session::Failure {
                code: "lock_not_held".into(),
                message: "the supervisor was not handed the instance lock for a starting build".into(),
            });
        })?;
        return Ok(());
    }
    if r.cancel_requested_at.is_some() {
        let r = update(&paths, |r| {
            r.state = BuildState::Cancelled;
            r.event("cancelled before new_instance.sh started");
        })?;
        remove_empty_instance(&r, true);
        return Ok(());
    }

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.log)
        .map_err(|e| Error::io("opening", &paths.log, e))?;
    let err_file = log_file.try_clone().map_err(|e| Error::io("opening", &paths.log, e))?;
    let mut cmd = Command::new("/bin/bash");
    cmd.args(&r.argv)
        .current_dir(&repo.root)
        .env("QENGINE_BUILD_ID", &r.id)
        .env("QENGINE_BUILD_DIR", &paths.dir)
        .env("QENGINE_BUILD_LOCK_FD", lock_fd.unwrap_or(-1).to_string())
        .env_remove("QENGINE_LOCK_FD")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file));
    // Its own group, so a cancel that has to kill can kill everything the build
    // started on this host. It writes its PID before exec, so a supervisor that
    // dies before recording it does not leave a running build nobody can find.
    let pid_path = std::ffi::CString::new(paths.dir.join("builder.pid").as_os_str().as_encoded_bytes())
        .map_err(|e| Error::internal("bad_path", e.to_string()))?;
    // SAFETY: only async-signal-safe calls between fork and exec: setpgid,
    // getpid, open, write and close, formatting into a stack buffer.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd = libc::open(
                pid_path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                0o600,
            );
            if fd >= 0 {
                let mut buf = [0u8; 16];
                let mut n = libc::getpid() as u32;
                let mut i = buf.len();
                loop {
                    i -= 1;
                    buf[i] = b'0' + (n % 10) as u8;
                    n /= 10;
                    if n == 0 {
                        break;
                    }
                }
                libc::write(fd, buf[i..].as_ptr() as *const libc::c_void, buf.len() - i);
                libc::close(fd);
            }
            Ok(())
        });
    }
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            update(&paths, |r| {
                r.state = BuildState::Failed;
                r.failure = Some(session::Failure {
                    code: "builder_spawn_failed".into(),
                    message: e.to_string(),
                });
            })?;
            return Ok(());
        }
    };
    let pgid = child.id() as i32;
    let builder = process::identify(pgid);
    update(&paths, |r| {
        r.builder = builder.clone();
        if r.state == BuildState::Starting {
            r.state = BuildState::Running;
        }
        r.event(format!("new_instance.sh started as {pgid}"));
    })?;
    log(&paths, &format!("new_instance.sh {pgid}: {}", r.argv.join(" ")));

    // Wait for it, passing on a cancel that arrived before the builder was
    // recorded, and killing the group if a cancelled build will not end.
    let mut signalled: Option<Instant> = None;
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break s;
        }
        if let Ok(r) = read_record(&paths.dir)
            && r.cancel_requested_at.is_some()
        {
            match signalled {
                None => {
                    // SAFETY: the child is ours and not yet reaped.
                    unsafe { libc::kill(pgid, libc::SIGTERM) };
                    signalled = Some(Instant::now());
                    log(&paths, "cancel requested: SIGTERM to new_instance.sh");
                }
                Some(t) if t.elapsed() > CANCEL_GRACE => {
                    log(
                        &paths,
                        "new_instance.sh did not end after SIGTERM: SIGKILL to its group",
                    );
                    kill_group(pgid);
                    signalled = Some(Instant::now());
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    // Anything of the build's own still in its group, if new_instance.sh itself
    // was killed before it could clear up. Its leader was this process's child,
    // reaped a moment ago, and a group with processes left in it keeps its
    // number, so this cannot reach another group.
    if group_alive(pgid) {
        kill_group(pgid);
    }
    let exit = {
        use std::os::unix::process::ExitStatusExt;
        BuildExit {
            code: status.code(),
            signal: status.signal(),
            at: session::now(),
        }
    };
    log(&paths, &format!("new_instance.sh exited {status}"));
    finish(repo, &paths, Some(exit), true)?;
    // The lock is released as this process exits; new_instance.sh's copy went
    // with it.
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct CancelReport {
    pub already_finished: bool,
    pub steps: Vec<String>,
    pub elapsed_ms: u128,
}

/// Wait for an ended build's supervisor to exit. finish() publishes the outcome
/// first, then removes the workspace and an instance directory the build made
/// and left empty, and the instance's lock goes only with the process. Whoever
/// sees the outcome would otherwise find the instance busy, or still there, for
/// as long as that takes: 6 ms for one directory fsync on Docker's overlayfs,
/// more for a workspace. False when the supervisor outlives the wait.
fn released(r: &Record, deadline: Instant) -> bool {
    r.supervisor
        .as_ref()
        .is_none_or(|sup| session::wait_gone(sup, deadline.max(Instant::now() + Duration::from_secs(2))))
}

/// Cancel a build. new_instance.sh gets SIGTERM and clears up after itself;
/// the supervisor then checks with cancel_build.sh. If neither is alive, this
/// does what they would have. Waits up to `timeout` for the build to end.
pub fn cancel(repo: &Repo, id: &str, timeout: Duration) -> Result<(Record, CancelReport)> {
    let started = Instant::now();
    let mut steps = Vec::new();
    let r = find(repo, id)?;
    if effective_state(&r).terminal() && r.state.terminal() {
        if !released(&r, started + timeout) {
            steps.push("its supervisor is still releasing the instance".into());
        }
        return Ok((
            r,
            CancelReport {
                already_finished: true,
                steps,
                elapsed_ms: started.elapsed().as_millis(),
            },
        ));
    }
    let r = update(&r.paths, |r| {
        if r.state.terminal() {
            return;
        }
        if r.cancel_requested_at.is_none() {
            r.cancel_requested_at = Some(session::now());
            r.event("cancel requested");
        }
        r.state = BuildState::Cancelling;
    })?;
    if let Some(b) = builder_of(&r).filter(process::alive) {
        process::signal(&b, libc::SIGTERM);
        steps.push(format!("SIGTERM to new_instance.sh {}", b.pid));
    }
    let deadline = started + timeout;
    loop {
        let r = find(repo, id)?;
        if r.state.terminal() {
            steps.push(format!("build ended {:?}", r.state));
            if !released(&r, deadline) {
                steps.push("its supervisor is still releasing the instance".into());
            }
            return Ok((
                r,
                CancelReport {
                    already_finished: false,
                    steps,
                    elapsed_ms: started.elapsed().as_millis(),
                },
            ));
        }
        let sup = r.supervisor.as_ref().is_some_and(process::alive);
        if !sup && (r.supervisor.is_some() || session::age_secs(&r.updated_at) >= 10) {
            // Nobody is left to settle it: do it here.
            if kill_builder(&r) {
                steps.push("SIGKILL to the build's process group".into());
            }
            steps.push("supervisor gone: cleaned up here".into());
            let r = finish(repo, &r.paths, None, false)?;
            return Ok((
                r,
                CancelReport {
                    already_finished: false,
                    steps,
                    elapsed_ms: started.elapsed().as_millis(),
                },
            ));
        }
        if Instant::now() >= deadline {
            return Err(Error::timeout(
                "cancel_timeout",
                format!("build {id} is still ending; run cancel again or wait for it"),
            )
            .with_details(json!({ "build": id, "steps": steps })));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Wait for a build to end. Its outcome is the result: ok when it succeeded,
/// and otherwise the error a caller branches on.
pub fn wait(repo: &Repo, id: &str, timeout: Duration) -> Result<Record> {
    let started = Instant::now();
    loop {
        let r = find(repo, id)?;
        let eff = effective_state(&r);
        if eff.terminal() {
            let released = released(&r, started + timeout);
            let failure = r.failure.clone();
            let msg = |default: &str| failure.as_ref().map(|f| f.message.clone()).unwrap_or(default.into());
            return match eff {
                BuildState::Succeeded if released => Ok(r),
                BuildState::Succeeded => Err(Error::timeout(
                    "wait_timeout",
                    format!("build {id} succeeded and its supervisor is still releasing the instance"),
                )
                .with_details(json!({ "state": eff }))),
                BuildState::Cancelled => Err(Error::new(
                    Status::Cancelled,
                    "build_cancelled",
                    format!("build {id} was cancelled"),
                )
                .with_details(json!({ "record": r }))),
                BuildState::Lost => Err(Error::internal("build_lost", msg("the build's processes are gone"))
                    .with_details(json!({ "record": r }))),
                _ => Err(
                    Error::new(Status::GuestFailure, "build_failed", msg("the build failed"))
                        .with_details(json!({ "record": r, "log": r.paths.log })),
                ),
            };
        }
        if started.elapsed() >= timeout {
            return Err(
                Error::timeout("wait_timeout", format!("build {id} is still {eff:?}; it continues"))
                    .with_details(json!({ "state": eff })),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The build's own account of itself: phases and resources from events.jsonl,
/// container IDs from the cidfiles.
pub fn resources(paths: &Paths) -> Value {
    let text = fs::read_to_string(&paths.events).unwrap_or_default();
    let mut phases = Vec::new();
    let mut images = Vec::new();
    let mut containers: Vec<Value> = Vec::new();
    let mut loops: Vec<Value> = Vec::new();
    let mut mounts: Vec<Value> = Vec::new();
    let mut cleanups = Vec::new();
    for line in text.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = e["kind"].as_str().unwrap_or("");
        match kind {
            "phase" => phases.push(json!({ "name": e["name"], "at": e["time"] })),
            "image" => images.push(json!({ "ref": e["ref"], "platform": e["platform"], "id": e["id"] })),
            "container" => {
                let cid = e["cidfile"]
                    .as_str()
                    .and_then(|f| fs::read_to_string(f).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                containers.push(json!({
                    "name": e["name"], "step": e["step"], "id": cid, "started_at": e["time"],
                    "released": false, "status": Value::Null,
                }));
            }
            "container_released" => {
                if let Some(c) = containers.iter_mut().rev().find(|c| c["name"] == e["name"]) {
                    c["released"] = true.into();
                    c["status"] = e["status"].clone();
                }
            }
            "loop" => loops.push(json!({
                "device": e["device"], "inode": e["inode"], "majmin": e["majmin"],
                "backing": e["backing"], "attached_at": e["time"], "released": false,
            })),
            "loop_released" => {
                for l in loops.iter_mut().filter(|l| l["device"] == e["device"]) {
                    if e.get("inode").is_none() || l["inode"] == e["inode"] {
                        l["released"] = true.into();
                    }
                }
            }
            "mount" => mounts.push(json!({
                "target": e["target"], "device": e["device"], "mounted_at": e["time"], "released": false,
            })),
            "mount_released" => {
                if let Some(m) = mounts
                    .iter_mut()
                    .rev()
                    .find(|m| m["target"] == e["target"] && m["device"] == e["device"])
                {
                    m["released"] = true.into();
                }
            }
            "cleanup" => cleanups.push(e.clone()),
            _ => {}
        }
    }
    json!({
        "phase": phases.last().map(|p| p["name"].clone()),
        "phases": phases,
        "images": images,
        "containers": containers,
        "loops": loops,
        "mounts": mounts,
        "cleanups": cleanups,
    })
}

/// The last lines of the build log.
fn log_tail(path: &Path, lines: usize) -> Vec<String> {
    let text = fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// The record plus a fresh look: process liveness, the instance lock, and the
/// build's phases and resources.
pub fn observe(r: &Record, detail: bool) -> Value {
    let mut v = json!({
        "effective_state": effective_state(r),
        "supervisor_alive": r.supervisor.as_ref().map(process::alive),
        "builder_alive": r.builder.as_ref().map(process::alive),
        "instance_locked": InstanceLock::held(&r.instance_dir),
        "workspace_present": r.paths.work.exists(),
    });
    let res = resources(&r.paths);
    v["phase"] = res["phase"].clone();
    if detail {
        v["resources"] = res;
        v["log_tail"] = json!(log_tail(&r.paths.log, 20));
        // What new_instance.sh resolved, once it has: profile, MONTERO,
        // mods and overlay, with where each came from.
        v["plan"] = fs::read_to_string(r.paths.dir.join("plan.env"))
            .ok()
            .and_then(|t| EnvFile::parse(&t).ok())
            .map(|f| profile::report(&f, profile::Origin::Plan))
            .unwrap_or(Value::Null);
    }
    v
}

/// Mark builds whose processes are gone as lost, settling them as cancel
/// would; with `remove`, delete finished builds whose cleanup found nothing
/// left. A build whose cleanup did not, or a failed build kept for a look,
/// is left alone unless `remove` is given, and even then never deleted while
/// cancel_build.sh reports anything of it attached.
pub fn prune(repo: &Repo, remove: bool) -> Result<Value> {
    let mut lost = Vec::new();
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for r in list_records(repo) {
        let mut r = r;
        if !r.state.terminal() && effective_state(&r) == BuildState::Lost {
            r = finish(repo, &r.paths, None, false)?;
            if r.state == BuildState::Lost {
                lost.push(r.id.clone());
            }
        }
        // One whose supervisor lives has published its outcome and is still
        // clearing up after it.
        if !remove || !r.state.terminal() || r.supervisor.as_ref().is_some_and(process::alive) {
            continue;
        }
        if !r.cleanup_ok() {
            let cleanup = run_cleanup(repo, &r.paths);
            r = update(&r.paths, |r| r.cleanup = Some(cleanup))?;
        }
        if r.cleanup_ok() {
            fs::remove_dir_all(&r.paths.dir).map_err(|e| Error::io("removing", &r.paths.dir, e))?;
            removed.push(r.id.clone());
        } else {
            kept.push(json!({ "id": r.id, "reason": "cleanup found resources still attached", "cleanup": r.cleanup }));
        }
    }
    // Directories of builds run by hand that failed: new_instance.sh keeps them,
    // and nothing here knows enough to remove them.
    let unmanaged: Vec<String> = fs::read_dir(builds_root(repo))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| !e.path().join("build.json").exists() && e.path().join("id").exists())
                .map(|e| e.path().display().to_string())
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "lost": lost, "removed": removed, "kept": kept, "unmanaged": unmanaged }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_args() {
        let r = BuildRequest {
            firmware: PathBuf::from("/fw/a b.img"),
            product_code: Some("JP24".into()),
            montero: Some(false),
            size: Some(8 << 30),
            force: true,
            ..Default::default()
        };
        assert_eq!(
            r.args("api-x"),
            [
                "--name",
                "api-x",
                "--firmware",
                "/fw/a b.img",
                "--size",
                "8589934592",
                "--product-code",
                "JP24",
                "--no-montero",
                "--force"
            ]
        );
    }

    #[test]
    fn request_args_for_profiles() {
        let r = BuildRequest {
            firmware: PathBuf::from("/fw.img"),
            profile: Some("ci".into()),
            montero_auto: true,
            mods: Some(String::new()),
            overlay: Some(PathBuf::from("/ov")),
            internal_drive: Some(true),
            ..Default::default()
        };
        assert_eq!(
            r.args("api-y"),
            [
                "--name",
                "api-y",
                "--firmware",
                "/fw.img",
                "--profile",
                "ci",
                "--montero-auto",
                "--mods",
                "",
                "--overlay",
                "/ov",
                "--internal-drive"
            ]
        );
        // Records from before profiles still read.
        let old: BuildRequest =
            serde_json::from_str(r#"{"firmware":"/f","device":null,"size":null,"product_code":null,"audio_card_name":null,"montero":true,"binwalk":false,"force":false}"#)
                .unwrap();
        assert_eq!(old.args("o"), ["--name", "o", "--firmware", "/f", "--montero"]);
    }

    #[test]
    fn resources_pair_allocations_with_releases() {
        let dir = std::env::temp_dir().join(format!("qe-build-res-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(dir.clone());
        fs::write(
            &paths.events,
            [
                r#"{"time":"t","kind":"phase","name":"rootfs"}"#,
                r#"{"time":"t","kind":"container","name":"qengine-x-rootfs.a","step":"rootfs","cidfile":"/nonexistent"}"#,
                r#"{"time":"t","kind":"loop","device":"/dev/loop3","inode":"8","majmin":"0:52","backing":"/out/r.img"}"#,
                r#"{"time":"t","kind":"mount","target":"/mnt/rootfs","device":"/dev/loop3"}"#,
                r#"{"time":"t","kind":"mount_released","target":"/mnt/rootfs","device":"/dev/loop3"}"#,
                "not json",
                r#"{"time":"t","kind":"phase","name":"rootfs-privileged"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let v = resources(&paths);
        assert_eq!(v["phase"], "rootfs-privileged");
        assert_eq!(v["containers"][0]["released"], false);
        assert_eq!(v["loops"][0]["released"], false);
        assert_eq!(v["mounts"][0]["released"], true);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failure_line_prefers_errors() {
        let dir = std::env::temp_dir().join(format!("qe-build-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("build.log");
        fs::write(&log, "--- a ---\nERROR: first\nsome detail\n--- kept ---\n").unwrap();
        assert_eq!(failure_line(&log), "ERROR: first");
        fs::write(&log, "plain\n--- x ---\n").unwrap();
        assert_eq!(failure_line(&log), "plain");
        fs::remove_dir_all(dir).unwrap();
    }
}
