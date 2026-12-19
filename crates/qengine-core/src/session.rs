//! Sessions: one QEMU process for one instance, started detached and found again
//! by ID from any later client.
//!
//! `start` resolves the launch with the session's own settings and refuses an
//! invalid one before anything is created. It then takes the instance's
//! `.run.lock`, the lock run_instance.sh takes on Linux, on macOS too, and
//! starts a supervisor in its own process session. The supervisor runs
//! run_instance.sh, which still builds the only QEMU command line, waits for
//! QMP, records what actually started and waits for QEMU to exit. The lock's
//! descriptor passes down to QEMU, so the instance stays locked for exactly as
//! long as QEMU or the supervisor lives, whatever happens to either client.
//!
//! Everything a session listens on is private: QMP and the serial console are
//! unix sockets in a 0700 directory, and the SSH forward and QEMU VNC bind to
//! 127.0.0.1. The record is rewritten atomically under its own lock, so a
//! reader never sees half of one. Processes are named by PID and start time,
//! so a stale record cannot signal whatever now holds its PID.

use crate::error::{Error, Result, Status};
use crate::host::Host;
use crate::instance::{self, Repo};
use crate::launch::{self, LaunchRequest, Virgl};
use crate::process::{self, ProcId};
use crate::qmp::Qmp;
use crate::registry::Registry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    /// Neither the supervisor nor QEMU is alive and nothing recorded an exit.
    Lost,
}

impl SessionState {
    pub fn terminal(self) -> bool {
        matches!(self, SessionState::Exited | SessionState::Failed | SessionState::Lost)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StartOptions {
    pub display: Option<String>,
    pub gl: Option<bool>,
    /// QEMU -snapshot: nothing is written back to any disk.
    pub ephemeral: bool,
    pub audio_backend: Option<String>,
    /// HOSTFWD entries, host ports already allocated.
    pub forwards: Vec<String>,
    pub require_accel: Option<String>,
    /// Seconds the supervisor allows QEMU to bring QMP up.
    pub start_timeout: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Paths {
    pub dir: PathBuf,
    pub runtime: PathBuf,
    pub record: PathBuf,
    pub lock: PathBuf,
    pub qmp: PathBuf,
    pub serial: PathBuf,
    pub serial_log: PathBuf,
    pub launcher_log: PathBuf,
    pub supervisor_log: PathBuf,
    /// TMPDIR for QEMU, where -snapshot keeps its overlays: on disk, not in
    /// tmpfs, and removed with the session.
    pub tmp: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub at: String,
    pub after_stop: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub at: String,
    pub what: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub record_version: u32,
    pub id: String,
    pub instance: String,
    pub instance_dir: PathBuf,
    pub repo_root: PathBuf,
    pub state: SessionState,
    pub created_at: String,
    pub updated_at: String,
    pub host: Value,
    pub options: StartOptions,
    /// The environment the session adds for the launcher.
    pub session_env: BTreeMap<String, String>,
    /// Architecture, product, firmware and accelerator, for every run's record.
    pub summary: Value,
    pub endpoints: Value,
    pub paths: Paths,
    /// The launch plan as resolved before starting.
    pub launch: Value,
    pub supervisor: Option<ProcId>,
    pub qemu: Option<ProcId>,
    /// What QMP reported once QEMU was up.
    pub accel_actual: Option<String>,
    pub qemu_version: Option<String>,
    pub stop_requested_at: Option<String>,
    pub exit: Option<Exit>,
    pub failure: Option<Failure>,
    pub events: Vec<Event>,
}

const MAX_EVENTS: usize = 64;

impl Record {
    fn event(&mut self, what: impl Into<String>) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(1);
        }
        self.events.push(Event {
            at: now(),
            what: what.into(),
        });
    }
}

/// UTC, RFC 3339, millisecond precision.
pub fn now() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most the buffer's length.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0;
    if !ok {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Ten characters from a 32-letter alphabet, 50 bits from /dev/urandom.
pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; 8];
    File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .map_err(|e| Error::io("reading", Path::new("/dev/urandom"), e))?;
    let mut n = u64::from_le_bytes(bytes);
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    Ok((0..10)
        .map(|_| {
            let c = ALPHABET[(n % 32) as usize] as char;
            n /= 32;
            c
        })
        .collect())
}

pub fn check_id(id: &str) -> Result<()> {
    if id.len() == 10 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(Error::invalid(
            "invalid_session_id",
            format!("'{id}' is not a session ID"),
        ))
    }
}

/// Where session records live: build/sessions in the checkout, or
/// $QENGINE_STATE_DIR.
pub fn state_root(repo: &Repo) -> PathBuf {
    match std::env::var_os("QENGINE_STATE_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => repo.root.join("build/sessions"),
    }
}

/// Where a session's sockets live. Short, because sun_path is 104 bytes on
/// macOS and the checkout's own path is often most of that.
pub fn runtime_root() -> PathBuf {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) if !d.is_empty() && Path::new(&d).is_absolute() => PathBuf::from(d).join("qengine"),
        _ => PathBuf::from(format!("/tmp/qengine-{uid}")),
    }
}

/// Create a directory only its owner can enter, or check that an existing one
/// is exactly that: not a symlink, owned by this user, no group or other access.
pub fn private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(_) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| Error::io("creating", parent, e))?;
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| Error::io("creating", path, e))?;
            private_dir_check(path)
        }
        Ok(_) => private_dir_check(path),
    }
}

fn private_dir_check(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path).map_err(|e| Error::io("checking", path, e))?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    if !m.is_dir() || m.uid() != uid {
        return Err(Error::conflict(
            "unsafe_directory",
            format!("{} is not a directory owned by this user", path.display()),
        ));
    }
    if m.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| Error::io("securing", path, e))?;
    }
    Ok(())
}

impl Paths {
    pub fn new(state_root: &Path, runtime_root: &Path, id: &str) -> Paths {
        Paths::from_dirs(state_root.join(id), runtime_root.join(id))
    }

    fn from_dirs(dir: PathBuf, runtime: PathBuf) -> Paths {
        // QEMU takes these inside option strings; a checkout path with a comma
        // or a space cannot carry the serial log, so it moves to the runtime
        // directory and is copied back when the session ends.
        let serial_log = if launch::qemu_option_path_ok(&dir.join("serial.log").display().to_string()) {
            dir.join("serial.log")
        } else {
            runtime.join("serial.log")
        };
        Paths {
            record: dir.join("session.json"),
            lock: dir.join("record.lock"),
            launcher_log: dir.join("launcher.log"),
            supervisor_log: dir.join("supervisor.log"),
            tmp: dir.join("tmp"),
            qmp: runtime.join("qmp.sock"),
            serial: runtime.join("serial.sock"),
            serial_log,
            dir,
            runtime,
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| Error::io("writing", &tmp, e))?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|e| Error::io("writing", &tmp, e))?;
    fs::rename(&tmp, path).map_err(|e| Error::io("replacing", path, e))?;
    if let Some(dir) = path.parent()
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

fn flock(file: &File, op: i32) -> std::io::Result<()> {
    // SAFETY: flock on a descriptor this File owns.
    if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// A record's runtime directory, if it is one this module would have made and
/// that is still private to this user: /tmp/qengine-<uid>/<id>, or <id> under a
/// directory named qengine that is this user's, not a symlink and closed to
/// everyone else. Only such a directory is ever removed.
fn runtime_ok(runtime: &Path, id: &str) -> bool {
    use std::path::Component;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    if !runtime.is_absolute()
        || !runtime
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        || runtime.file_name().is_none_or(|n| n != id)
    {
        return false;
    }
    let Some(parent) = runtime.parent() else { return false };
    if parent == Path::new(&format!("/tmp/qengine-{uid}")) {
        return private_dir_ok(parent, uid);
    }
    parent.file_name().is_some_and(|n| n == "qengine") && private_dir_ok(parent, uid)
}

fn private_dir_ok(dir: &Path, uid: u32) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
}

/// Remove a session's sockets, only from a directory runtime_ok accepts.
fn remove_runtime(paths: &Paths, id: &str) {
    if runtime_ok(&paths.runtime, id)
        && !paths.runtime.starts_with(&paths.dir)
        && !paths.dir.starts_with(&paths.runtime)
    {
        let _ = fs::remove_dir_all(&paths.runtime);
    }
}

/// Read a session record. Its paths are rebuilt from where it was found and its
/// ID rather than taken from the file, so a hand-edited or forged record cannot
/// point stop or prune at anything outside the session's own directories.
pub fn read_record(paths_dir: &Path) -> Result<Record> {
    let path = paths_dir.join("session.json");
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::invalid("session_not_found", format!("no session record at {}", path.display()))
        } else {
            Error::io("reading", &path, e)
        }
    })?;
    let mut r: Record = serde_json::from_slice(&bytes)
        .map_err(|e| Error::internal("session_record_invalid", format!("{}: {e}", path.display())))?;
    let dir_name = paths_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if r.id != dir_name || check_id(&r.id).is_err() || instance::check_name(&r.instance).is_err() {
        return Err(Error::internal(
            "session_record_invalid",
            format!("{} does not belong to session {dir_name}", path.display()),
        ));
    }
    let runtime = if runtime_ok(&r.paths.runtime, &r.id) {
        r.paths.runtime.clone()
    } else {
        runtime_root().join(&r.id)
    };
    r.paths = Paths::from_dirs(paths_dir.to_path_buf(), runtime);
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
    flock(&lock, libc::LOCK_EX).map_err(|e| Error::io("locking", &paths.lock, e))?;
    let mut r = read_record(&paths.dir)?;
    f(&mut r);
    r.updated_at = now();
    write_atomic(
        &paths.record,
        &serde_json::to_vec_pretty(&r).expect("records serialize"),
    )?;
    Ok(r)
}

/// The instance's lifetime lock, the same file run_instance.sh locks on Linux.
pub struct InstanceLock {
    file: File,
    pub path: PathBuf,
}

impl InstanceLock {
    pub fn acquire(instance_dir: &Path) -> Result<InstanceLock> {
        let path = instance_dir.join(".run.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&path)
            .map_err(|e| Error::io("opening", &path, e))?;
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => Ok(InstanceLock { file, path }),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Err(Error::conflict(
                "instance_busy",
                format!(
                    "{} is locked: a session or run_instance.sh is already running it",
                    instance_dir.display()
                ),
            )),
            Err(e) => Err(Error::io("locking", &path, e)),
        }
    }

    /// Whether anything holds the lock now, without keeping it.
    pub fn held(instance_dir: &Path) -> bool {
        let path = instance_dir.join(".run.lock");
        let Ok(file) = File::open(&path) else { return false };
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {
                let _ = flock(&file, libc::LOCK_UN);
                false
            }
            Err(_) => true,
        }
    }

    pub fn into_raw_fd(self) -> RawFd {
        self.file.into_raw_fd()
    }
}

/// Whether a TCP port can be bound on this address now.
fn tcp_free(addr: &str, port: u16) -> bool {
    let addr = if addr.is_empty() { "0.0.0.0" } else { addr };
    std::net::TcpListener::bind((addr, port)).is_ok()
}

fn udp_free(addr: &str, port: u16) -> bool {
    let addr = if addr.is_empty() { "0.0.0.0" } else { addr };
    std::net::UdpSocket::bind((addr, port)).is_ok()
}

/// A --forward request, `tcp:8086:80`, `tcp::80` for any free host port, or
/// `udp:127.0.0.1:5000:5000`, as the HOSTFWD entry run_qemu.sh takes. Host ports
/// default to loopback; a free one is picked when none is given.
pub fn forward_entry(spec: &str) -> Result<String> {
    let bad = || {
        Error::invalid(
            "invalid_forward",
            format!("forward '{spec}' is not proto:[address:]host-port:guest-port, as tcp:8086:80 or tcp::80"),
        )
    };
    let parts: Vec<&str> = spec.split(':').collect();
    let (proto, addr, hp, gp) = match parts.as_slice() {
        [p, hp, gp] => (*p, "127.0.0.1", *hp, *gp),
        [p, a, hp, gp] => (*p, *a, *hp, *gp),
        _ => return Err(bad()),
    };
    let gp: u16 = gp.parse().ok().filter(|p| *p > 0).ok_or_else(bad)?;
    let hp: u16 = match hp {
        "" | "0" => {
            let port = match proto {
                "tcp" => std::net::TcpListener::bind((addr, 0)).and_then(|l| l.local_addr()),
                "udp" => std::net::UdpSocket::bind((addr, 0)).and_then(|s| s.local_addr()),
                _ => return Err(bad()),
            };
            port.map_err(|e| Error::conflict("port_unavailable", format!("no free {proto} port on {addr}: {e}")))?
                .port()
        }
        p => p.parse().ok().filter(|p| *p > 0).ok_or_else(bad)?,
    };
    let entry = format!("{proto}:{addr}:{hp}-:{gp}");
    launch::parse_hostfwd(&entry).ok_or_else(bad)?;
    Ok(entry)
}

/// The inputs a session start needs besides the instance name.
pub struct StartRequest<'a> {
    pub repo: &'a Repo,
    pub registry: &'a Registry,
    pub host: &'a dyn Host,
    pub instance: &'a str,
    pub options: StartOptions,
    /// The qengine binary, run again as the supervisor.
    pub program: PathBuf,
    /// How long this call waits for the session to come up. The session itself
    /// continues past it.
    pub wait: Duration,
}

fn session_env(paths: &Paths, id: &str, o: &StartOptions) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("QENGINE_SESSION".to_string(), id.to_string());
    env.insert("LISTEN_ADDR".into(), "127.0.0.1".into());
    env.insert("QMP_SOCKET".into(), paths.qmp.display().to_string());
    env.insert("SERIAL_SOCKET".into(), paths.serial.display().to_string());
    env.insert("SERIAL_LOG".into(), paths.serial_log.display().to_string());
    if o.ephemeral {
        env.insert("SNAPSHOT".into(), "1".into());
    }
    if !o.forwards.is_empty() {
        env.insert("HOSTFWD".into(), o.forwards.join(" "));
    }
    env
}

/// Sessions on this host that are still alive for an instance.
pub fn active_for(state_root: &Path, instance_dir: &Path) -> Vec<String> {
    list_records(state_root)
        .into_iter()
        .filter(|r| r.instance_dir == instance_dir && !effective_state(r).terminal())
        .map(|r| r.id)
        .collect()
}

pub fn start(req: StartRequest) -> Result<Record> {
    let id = new_id()?;
    let state = state_root(req.repo);
    let paths = Paths::new(&state, &runtime_root(), &id);
    let env = session_env(&paths, &id, &req.options);

    // Resolve first. Nothing is created or locked for a launch that cannot work.
    let launch_req = LaunchRequest {
        repo_root: req.repo.root.clone(),
        caller_env: std::env::vars().collect(),
        display: req.options.display.clone(),
        virgl: req.options.gl.map(|g| if g { Virgl::On } else { Virgl::Off }),
        session_env: {
            let mut e = env.clone();
            if let Some(b) = &req.options.audio_backend {
                e.insert("AUDIODEV_BACKEND".into(), b.clone());
            }
            e
        },
    };
    let report = instance::inspect(req.repo, req.registry, req.instance, &launch_req, req.host)?;
    if !report.launchable_here {
        let reasons: Vec<&str> = report
            .problems
            .iter()
            .chain(report.launch.problems.iter())
            .map(|n| n.message.as_str())
            .collect();
        return Err(Error::invalid(
            "instance_not_launchable",
            format!("{} cannot start: {}", req.instance, reasons.join("; ")),
        )
        .with_details(
            json!({ "state": report.state, "problems": report.problems, "launch_problems": report.launch.problems }),
        ));
    }
    if let Some(want) = &req.options.require_accel
        && report.launch.qemu.accel.value != *want
    {
        return Err(Error::unsupported(
            "accel_unavailable",
            format!(
                "{want} was required and this host would use {}",
                report.launch.qemu.accel.value
            ),
        ));
    }
    // A session promises private listeners and one QEMU process it can follow.
    // QEMU_EXTRA_ARGS could add a public listener or -daemonize, so a session
    // refuses it; the audio backend lands in a word-split argument, so it must
    // be one word.
    if report
        .launch
        .inputs
        .get("QEMU_EXTRA_ARGS")
        .is_some_and(|v| !v.value.trim().is_empty())
    {
        return Err(Error::invalid(
            "extra_args_in_session",
            "QEMU_EXTRA_ARGS is set; a session cannot vouch for arguments it does not know, so unset it",
        ));
    }
    if let Some(b) = report.launch.inputs.get("AUDIODEV_BACKEND")
        && !b
            .value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ",=._/:-".contains(c))
    {
        return Err(Error::invalid(
            "invalid_audio_backend",
            format!(
                "AUDIODEV_BACKEND '{}' must be one word of letters, digits and ,=._/:-",
                b.value
            ),
        ));
    }
    if req.options.ephemeral && !report.launch.snapshot {
        return Err(Error::internal(
            "snapshot_not_planned",
            "ephemeral start resolved without -snapshot",
        ));
    }
    for l in &report.launch.listeners {
        if l.port.is_some() && !l.loopback {
            return Err(Error::internal(
                "public_listener",
                format!("session would listen on every interface for {}", l.kind),
            ));
        }
    }

    let lock = InstanceLock::acquire(&report.directory).map_err(|e| {
        if e.code != "instance_busy" {
            return e;
        }
        // A start that won the lock a moment ago writes its record just after;
        // give it that moment so the refusal can name the session.
        let until = Instant::now() + Duration::from_secs(1);
        let mut active = active_for(&state, &report.directory);
        while active.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            active = active_for(&state, &report.directory);
        }
        e.with_details(json!({ "sessions": active }))
    })?;

    for f in &report.launch.forwards {
        let free = if f.protocol == "udp" {
            udp_free(&f.host_address, f.host_port)
        } else {
            tcp_free(&f.host_address, f.host_port)
        };
        if !free {
            return Err(Error::conflict(
                "port_in_use",
                format!(
                    "{} port {} on {} is taken; free it or change the instance's port",
                    f.id, f.host_port, f.host_address
                ),
            )
            .with_details(json!({ "forward": f })));
        }
    }
    if let Some(vnc) = report.launch.listeners.iter().find(|l| l.kind == "qemu_vnc")
        && let Some(p) = vnc.port
        && !tcp_free(&vnc.address, p)
    {
        return Err(Error::conflict(
            "port_in_use",
            format!("QEMU VNC port {p} is taken; change VNC_DISPLAY"),
        ));
    }

    private_dir(&state)?;
    private_dir(&paths.dir)?;
    private_dir(paths.runtime.parent().unwrap_or(Path::new("/tmp")))?;
    private_dir(&paths.runtime)?;
    private_dir(&paths.tmp)?;

    let plan = &report.launch;
    let endpoint = |kind: &str| {
        plan.listeners.iter().find(|l| l.kind == kind).and_then(|l| {
            l.port
                .map(|p| format!("{}:{p}", if l.address.is_empty() { "0.0.0.0" } else { &l.address }))
        })
    };
    let now = now();
    let mut record = Record {
        record_version: RECORD_VERSION,
        id: id.clone(),
        instance: req.instance.to_string(),
        instance_dir: report.directory.clone(),
        repo_root: req.repo.root.clone(),
        state: SessionState::Starting,
        created_at: now.clone(),
        updated_at: now,
        host: json!({ "hostname": hostname(), "os": req.host.os(), "machine": req.host.machine() }),
        options: req.options.clone(),
        session_env: env.clone(),
        summary: json!({
            "device": plan.device.value,
            "arch": plan.arch.value,
            "product": report.product.code.clone().or(report.product.builder_default.clone()),
            "product_source": report.product.source,
            "firmware": report.firmware.recorded,
            "accel_planned": plan.qemu.accel.value,
            "display": plan.display.mode,
        }),
        endpoints: json!({
            "ssh": endpoint("ssh"),
            "vnc": endpoint("qemu_vnc"),
            "engine_vnc": endpoint("engine_vnc"),
            "forwards": plan.forwards,
            "qmp": paths.qmp,
            "serial": paths.serial,
        }),
        paths: paths.clone(),
        launch: serde_json::to_value(plan).expect("plans serialize"),
        supervisor: None,
        qemu: None,
        accel_actual: None,
        qemu_version: None,
        stop_requested_at: None,
        exit: None,
        failure: None,
        events: Vec::new(),
    };
    record.event(format!("created; lock {}", lock.path.display()));
    write_atomic(
        &paths.record,
        &serde_json::to_vec_pretty(&record).expect("records serialize"),
    )?;

    let fd = lock.into_raw_fd();
    let mut cmd = Command::new(&req.program);
    cmd.arg("--root")
        .arg(&req.repo.root)
        .arg("__supervise")
        .arg(&id)
        .envs(&env)
        .env("QENGINE_LOCK_FD", fd.to_string())
        .env("QENGINE_STATE_DIR", &state)
        .env("TMPDIR", &paths.tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(b) = &req.options.audio_backend {
        cmd.env("AUDIODEV_BACKEND", b);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Keep the lock across exec, into the supervisor and on to QEMU.
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    // SAFETY: the descriptor came from into_raw_fd above and is ours to close;
    // the supervisor holds its own copy now.
    unsafe { libc::close(fd) };
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let r = update(&paths, |r| {
                r.state = SessionState::Failed;
                r.failure = Some(Failure {
                    code: "supervisor_spawn_failed".into(),
                    message: e.to_string(),
                });
            })?;
            let _ = fs::remove_dir_all(&paths.runtime);
            return Err(
                Error::internal("supervisor_spawn_failed", e.to_string()).with_details(json!({ "session": r.id }))
            );
        }
    };

    let deadline = Instant::now() + req.wait;
    loop {
        let r = read_record(&paths.dir)?;
        if r.state != SessionState::Starting {
            return match r.state {
                SessionState::Running => {
                    reap(&mut child);
                    Ok(r)
                }
                _ => {
                    // The supervisor releases the instance as it exits, just
                    // after this record; report the failure once it has.
                    let until = Instant::now() + Duration::from_secs(5);
                    while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let (code, message) = match &r.failure {
                        Some(f) => (f.code.clone(), f.message.clone()),
                        None => (
                            "start_failed".to_string(),
                            "the session ended while starting".to_string(),
                        ),
                    };
                    Err(Error::new(Status::GuestFailure, &code, message)
                        .with_details(json!({ "session": r.id, "record": r })))
                }
            };
        }
        if let Ok(Some(status)) = child.try_wait() {
            // The supervisor exited. If it left the record starting it died
            // before writing an outcome; either way the branch above reports
            // whatever the record now says.
            update(&paths, |r| {
                if r.state == SessionState::Starting {
                    // Nothing is left to record QEMU's exit or release it, so a
                    // QEMU the supervisor already started goes with it.
                    if let Some(q) = r.qemu.clone().filter(process::alive) {
                        process::signal(&q, libc::SIGKILL);
                        wait_gone(&q, Instant::now() + Duration::from_secs(2));
                    }
                    r.state = SessionState::Failed;
                    r.failure = Some(Failure {
                        code: "supervisor_died".into(),
                        message: format!(
                            "the supervisor exited ({status}) before QEMU came up; see {}",
                            paths.supervisor_log.display()
                        ),
                    });
                }
            })?;
            continue;
        }
        if Instant::now() >= deadline {
            return Err(Error::timeout(
                "start_timeout",
                format!("session {id} is still starting; it continues, stop it with `qengine stop {id}`"),
            )
            .with_details(json!({ "session": id })));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The supervisor is this process's child until the caller exits; reap it if
/// it has already finished so it does not linger as a zombie meanwhile.
fn reap(child: &mut Child) {
    let _ = child.try_wait();
}

fn log(paths: &Paths, msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.supervisor_log)
    {
        let _ = writeln!(f, "{} {msg}", now());
    }
}

fn exit_of(status: std::process::ExitStatus, after_stop: bool) -> Exit {
    use std::os::unix::process::ExitStatusExt;
    Exit {
        code: status.code(),
        signal: status.signal(),
        at: now(),
        after_stop,
    }
}

/// The accelerator a running QEMU uses. QMP's query-accelerators answers on
/// QEMU 10.1 and later. Before that, the process's own command line does:
/// run_qemu.sh passes exactly one -accel and QEMU refuses to start when that
/// one is unavailable, so a QEMU that is up is using it.
fn accel_of(q: &mut Qmp, pid: i32) -> Option<String> {
    if let Some(a) = q
        .execute("query-accelerators", None)
        .ok()
        .and_then(|a| a.get("enabled").and_then(Value::as_str).map(str::to_string))
    {
        return Some(a);
    }
    let argv = process::argv(pid)?;
    let accels: Vec<&String> = argv.windows(2).filter(|w| w[0] == "-accel").map(|w| &w[1]).collect();
    match accels.as_slice() {
        [one] => Some(one.split(',').next().unwrap_or(one).to_string()),
        _ => None,
    }
}

fn qmp_up(paths: &Paths, pid: i32) -> Option<(String, Option<String>, Option<String>)> {
    if !paths.qmp.exists() {
        return None;
    }
    let mut q = Qmp::connect(&paths.qmp, Duration::from_secs(2)).ok()?;
    let status = q.execute("query-status", None).ok()?;
    let accel = accel_of(&mut q, pid);
    let version = q.greeting["QMP"]["version"]["qemu"].as_object().map(|v| {
        format!(
            "{}.{}.{}",
            v.get("major").unwrap_or(&json!(0)),
            v.get("minor").unwrap_or(&json!(0)),
            v.get("micro").unwrap_or(&json!(0))
        )
    });
    Some((
        status
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        accel,
        version,
    ))
}

/// The detached half of `start`: runs the launcher, records what started and
/// how it ended, then releases the instance by exiting.
pub fn supervise(repo: &Repo, id: &str) -> Result<()> {
    check_id(id)?;
    let state = state_root(repo);
    let record = read_record(&state.join(id))?;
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
    // Launch only under the lock start took: the inherited descriptor must be
    // the instance's .run.lock and hold it. QENGINE_SESSION in the environment
    // alone is not that proof.
    let lock_path = record.instance_dir.join(".run.lock");
    let lock_ok = lock_fd.is_some_and(|fd| {
        // SAFETY: fstat and flock on a descriptor number from the environment;
        // a bad number fails both.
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
    if !lock_ok || r.state != SessionState::Starting || r.qemu.is_some() {
        update(&paths, |r| {
            if r.state.terminal() {
                return;
            }
            r.state = SessionState::Failed;
            r.failure = Some(Failure {
                code: "lock_not_held".into(),
                message: "the supervisor was not handed the instance lock for a starting session".into(),
            });
        })?;
        return Ok(());
    }
    if r.stop_requested_at.is_some() {
        update(&paths, |r| {
            r.state = SessionState::Failed;
            r.failure = Some(Failure {
                code: "cancelled".into(),
                message: "stopped before QEMU was started".into(),
            });
            r.event("cancelled before launch");
        })?;
        remove_runtime(&paths, id);
        return Ok(());
    }

    let open_log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&paths.launcher_log)
            .map_err(|e| Error::io("opening", &paths.launcher_log, e))
    };
    let mut cmd = Command::new("/bin/bash");
    cmd.arg(repo.run_instance()).args(["--name", &record.instance]);
    if let Some(d) = &record.options.display {
        cmd.args(["--display", d]);
    }
    match record.options.gl {
        Some(true) => {
            cmd.arg("--gl");
        }
        Some(false) => {
            cmd.arg("--no-gl");
        }
        None => {}
    }
    cmd.stdin(Stdio::null()).stdout(open_log()?).stderr(open_log()?);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            update(&paths, |r| {
                r.state = SessionState::Failed;
                r.failure = Some(Failure {
                    code: "launcher_spawn_failed".into(),
                    message: e.to_string(),
                });
            })?;
            return Ok(());
        }
    };
    let pid = child.id() as i32;
    let qemu = process::identify(pid);
    update(&paths, |r| {
        r.qemu = qemu.clone();
        r.event(format!("launcher started as pid {pid}"));
    })?;
    log(&paths, &format!("launcher pid {pid}"));

    let deadline = Instant::now() + Duration::from_secs(record.options.start_timeout.max(5));
    let mut stop_sent = false;
    let mut running = false;
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        let current = read_record(&paths.dir)?;
        if current.stop_requested_at.is_some() && !running && !stop_sent {
            // A stop while starting: nothing is up to power down cleanly.
            if let Some(q) = &current.qemu {
                process::signal(q, libc::SIGTERM);
            }
            stop_sent = true;
        }
        if !running && let Some((status, accel, version)) = qmp_up(&paths, pid) {
            running = true;
            let exe_now = process::identify(pid);
            let mismatch = current
                .options
                .require_accel
                .as_ref()
                .filter(|want| accel.as_deref() != Some(want.as_str()))
                .cloned();
            // A required accelerator that is missing is a failure from the first
            // moment the record says anything about QEMU being up.
            update(&paths, |r| {
                if let Some(q) = exe_now.clone() {
                    r.qemu = Some(q);
                }
                r.accel_actual = accel.clone();
                r.qemu_version = version.clone();
                if let Some(want) = &mismatch {
                    r.failure = Some(Failure {
                        code: "accel_unavailable".into(),
                        message: format!(
                            "{want} was required and QEMU reports {}",
                            accel.as_deref().unwrap_or("none")
                        ),
                    });
                    r.stop_requested_at.get_or_insert_with(now);
                } else if r.stop_requested_at.is_none() {
                    r.state = SessionState::Running;
                }
                r.event(format!(
                    "QMP up, guest {status}, accelerator {}",
                    accel.as_deref().unwrap_or("unknown")
                ));
            })?;
            log(&paths, &format!("QMP up ({status}), accel {accel:?}"));
            if mismatch.is_some() {
                if let Ok(mut q) = Qmp::connect(&paths.qmp, Duration::from_secs(2)) {
                    let _ = q.execute("quit", None);
                }
                let until = Instant::now() + Duration::from_secs(5);
                while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if let Some(q) = &exe_now {
                    process::signal(q, libc::SIGKILL);
                }
            }
            continue;
        }
        if !running && Instant::now() >= deadline {
            if let Some(q) = &current.qemu {
                process::signal(q, libc::SIGKILL);
            }
            update(&paths, |r| {
                r.failure = Some(Failure {
                    code: "start_timeout".into(),
                    message: format!("QMP did not come up within {} s", r.options.start_timeout),
                });
            })?;
            break child
                .wait()
                .map_err(|e| Error::internal("wait_failed", e.to_string()))?;
        }
        if running {
            // Nothing else to watch until QEMU exits.
            break child
                .wait()
                .map_err(|e| Error::internal("wait_failed", e.to_string()))?;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    log(&paths, &format!("launcher exited: {status}"));
    let tail = fs::read_to_string(&paths.launcher_log)
        .map(|s| {
            s.lines()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if paths.serial_log.starts_with(&paths.runtime) {
        let _ = fs::copy(&paths.serial_log, paths.dir.join("serial.log"));
    }
    update(&paths, |r| {
        let after_stop = r.stop_requested_at.is_some();
        r.exit = Some(exit_of(status, after_stop));
        r.state = if r.state == SessionState::Starting && !running {
            if r.failure.is_none() {
                r.failure = Some(Failure {
                    code: if after_stop {
                        "cancelled".into()
                    } else {
                        "launch_failed".into()
                    },
                    message: if tail.is_empty() {
                        format!("the launcher exited with {status}")
                    } else {
                        tail.clone()
                    },
                });
            }
            SessionState::Failed
        } else if r.failure.is_some() {
            SessionState::Failed
        } else {
            SessionState::Exited
        };
        r.event(format!("QEMU exited: {status}"));
    })?;
    remove_runtime(&paths, id);
    let _ = fs::remove_dir_all(&paths.tmp);
    Ok(())
}

/// What a record says, corrected by what is actually running.
pub fn effective_state(r: &Record) -> SessionState {
    let qemu = r.qemu.as_ref().is_some_and(process::alive);
    if r.state.terminal() {
        // An ending recorded while the recorded QEMU still runs is not an end;
        // it stays reachable by stop.
        return if qemu { SessionState::Stopping } else { r.state };
    }
    let sup = r.supervisor.as_ref().is_some_and(process::alive);
    if sup || qemu {
        r.state
    } else if r.supervisor.is_none() && r.qemu.is_none() && age_secs(&r.created_at) < 10 {
        // Created, supervisor not yet recorded.
        r.state
    } else {
        SessionState::Lost
    }
}

fn age_secs(rfc3339: &str) -> u64 {
    // Records are written by this module, so the prefix is fixed width.
    let parse = || -> Option<u64> {
        let (y, mo, d) = (
            rfc3339.get(0..4)?.parse::<i64>().ok()?,
            rfc3339.get(5..7)?.parse::<i64>().ok()?,
            rfc3339.get(8..10)?.parse::<i64>().ok()?,
        );
        let (h, mi, s) = (
            rfc3339.get(11..13)?.parse::<i64>().ok()?,
            rfc3339.get(14..16)?.parse::<i64>().ok()?,
            rfc3339.get(17..19)?.parse::<i64>().ok()?,
        );
        let y2 = if mo <= 2 { y - 1 } else { y };
        let era = y2.div_euclid(400);
        let yoe = y2 - era * 400;
        let mp = (mo + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146097 + doe - 719468;
        let then = days * 86400 + h * 3600 + mi * 60 + s;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
        Some((now - then).max(0) as u64)
    };
    parse().unwrap_or(u64::MAX)
}

/// The record plus what a fresh look finds: process liveness and, for a running
/// session, QMP's own answer. This is how a later client reconnects.
pub fn observe(r: &Record, query_qmp: bool) -> Value {
    let sup = r.supervisor.as_ref().map(process::alive);
    let qemu = r.qemu.as_ref().map(process::alive);
    let effective = effective_state(r);
    let qmp = if query_qmp && qemu == Some(true) && matches!(effective, SessionState::Running | SessionState::Stopping)
    {
        match Qmp::connect(&r.paths.qmp, Duration::from_secs(2)).and_then(|mut q| q.execute("query-status", None)) {
            Ok(s) => json!({ "reachable": true, "status": s.get("status"), "running": s.get("running") }),
            Err(e) => json!({ "reachable": false, "error": e }),
        }
    } else {
        Value::Null
    };
    json!({
        "effective_state": effective,
        "supervisor_alive": sup,
        "qemu_alive": qemu,
        "qmp": qmp,
        "instance_locked": InstanceLock::held(&r.instance_dir),
    })
}

pub fn list_records(state_root: &Path) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(state_root) else {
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
    read_record(&state_root(repo).join(id)).map_err(|e| {
        if e.code == "session_not_found" {
            Error::invalid("session_not_found", format!("no session {id} on this host"))
        } else {
            e
        }
    })
}

#[derive(Debug, Serialize)]
pub struct StopReport {
    pub already_stopped: bool,
    pub steps: Vec<String>,
    pub elapsed_ms: u128,
}

fn wait_gone(p: &ProcId, until: Instant) -> bool {
    while Instant::now() < until {
        if !process::alive(p) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !process::alive(p)
}

fn alive_any(r: &Record) -> bool {
    r.supervisor.as_ref().is_some_and(process::alive) || r.qemu.as_ref().is_some_and(process::alive)
}

fn qmp_command(paths: &Paths, command: &str, deadline: Instant) -> Result<Value> {
    let left = deadline
        .saturating_duration_since(Instant::now())
        .clamp(Duration::from_millis(200), Duration::from_secs(2));
    Qmp::connect(&paths.qmp, left).and_then(|mut q| q.execute(command, None))
}

/// Stop a session in any state; repeating it is harmless. Within one deadline
/// the guest is asked to power off for the first 60% of it, QEMU is quit through
/// QMP until 80%, then sent SIGTERM and at 90% SIGKILL, each only while its PID
/// and start time still name the recorded QEMU. The record is read again on
/// every pass, so a QEMU the supervisor publishes late is still reached. If
/// QEMU outlives the deadline the session stays stopping and this times out.
pub fn stop(repo: &Repo, id: &str, timeout: Duration, force: bool) -> Result<(Record, StopReport)> {
    let started = Instant::now();
    let deadline = started + timeout;
    let r = find(repo, id)?;
    let paths = r.paths.clone();
    let report = |steps: Vec<String>, already_stopped| StopReport {
        already_stopped,
        steps,
        elapsed_ms: started.elapsed().as_millis(),
    };
    if effective_state(&r).terminal() {
        let r = update(&paths, |r| {
            if !r.state.terminal() && !alive_any(r) {
                r.state = SessionState::Lost;
                r.event("found lost at stop");
            }
        })?;
        return Ok((r, report(Vec::new(), true)));
    }
    update(&paths, |r| {
        r.stop_requested_at.get_or_insert_with(now);
        if r.state == SessionState::Running {
            r.state = SessionState::Stopping;
        }
        r.event(if force {
            "stop requested (force)"
        } else {
            "stop requested"
        });
    })?;
    let at = |f: f32| started + timeout.mul_f32(f);
    let (graceful_until, quit_until, term_until) = (at(0.6), at(0.8), at(0.9));
    let mut steps: Vec<String> = Vec::new();
    let (mut powerdown, mut quit, mut term, mut kill) = (false, false, false, false);
    loop {
        let cur = read_record(&paths.dir)?;
        let now_i = Instant::now();
        match cur.qemu.clone().filter(process::alive) {
            Some(q) => {
                if !force && !powerdown && cur.state != SessionState::Starting && now_i < graceful_until {
                    powerdown = true;
                    steps.push(match qmp_command(&paths, "system_powerdown", graceful_until) {
                        Ok(_) => "system_powerdown".into(),
                        Err(e) => format!("system_powerdown failed: {}", e.message),
                    });
                } else if !quit && (force || cur.state == SessionState::Starting || now_i >= graceful_until) {
                    quit = true;
                    if powerdown {
                        steps.push("guest did not power off".into());
                    }
                    steps.push(match qmp_command(&paths, "quit", quit_until) {
                        Ok(_) => "quit".into(),
                        Err(e) => format!("quit failed: {}", e.message),
                    });
                } else if quit && !term && now_i >= quit_until {
                    term = true;
                    if process::signal(&q, libc::SIGTERM) {
                        steps.push("SIGTERM".into());
                    }
                } else if term && !kill && now_i >= term_until {
                    kill = true;
                    if process::signal(&q, libc::SIGKILL) {
                        steps.push("SIGKILL".into());
                    }
                }
            }
            None if cur.state.terminal() => {
                // The supervisor holds the instance lock until it exits, just
                // after writing this; wait for that, so a start straight after
                // succeeds.
                if let Some(sup) = &cur.supervisor {
                    wait_gone(sup, deadline.max(Instant::now() + Duration::from_secs(2)));
                }
                return Ok((cur, report(steps, false)));
            }
            None if !cur.supervisor.as_ref().is_some_and(process::alive) => {
                // Nothing will record the end, so stop does, rechecking under
                // the record's lock in case either process has just appeared.
                let cur = update(&paths, |r| {
                    if r.state.terminal() || alive_any(r) {
                        return;
                    }
                    r.state = if r.qemu.is_some() {
                        SessionState::Exited
                    } else {
                        SessionState::Failed
                    };
                    if r.qemu.is_none() && r.failure.is_none() {
                        r.failure = Some(Failure {
                            code: "cancelled".into(),
                            message: "stopped before QEMU was started".into(),
                        });
                    }
                    if r.exit.is_none() && r.qemu.is_some() {
                        r.exit = Some(Exit {
                            code: None,
                            signal: None,
                            at: now(),
                            after_stop: true,
                        });
                    }
                    r.event("supervisor gone; stop recorded the end");
                })?;
                if cur.state.terminal() {
                    remove_runtime(&paths, id);
                    return Ok((cur, report(steps, false)));
                }
            }
            // The supervisor is alive and QEMU is not (yet, or any longer): it
            // either cancels the launch or records the exit.
            None => {}
        }
        if Instant::now() >= deadline {
            let cur = read_record(&paths.dir)?;
            return Err(Error::timeout(
                "stop_timeout",
                format!(
                    "session {id} did not stop within {} s; it stays stopping, run stop again",
                    timeout.as_secs()
                ),
            )
            .with_details(json!({ "session": id, "steps": steps, "state": effective_state(&cur) })));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Mark sessions whose processes are all gone as lost and remove their sockets.
/// With `remove`, delete finished sessions' records and logs too. Every change
/// is decided again under the record's lock, so a session that has just written
/// its own exit keeps it.
pub fn prune(repo: &Repo, remove: bool) -> Result<Value> {
    let mut lost = Vec::new();
    let mut removed = Vec::new();
    for r in list_records(&state_root(repo)) {
        let mut marked = false;
        let r = if !r.state.terminal() && effective_state(&r) == SessionState::Lost {
            update(&r.paths, |r| {
                if !r.state.terminal() && !alive_any(r) && effective_state(r) == SessionState::Lost {
                    r.state = SessionState::Lost;
                    r.event("marked lost by prune");
                    marked = true;
                }
            })?
        } else {
            r
        };
        if marked {
            remove_runtime(&r.paths, &r.id);
            lost.push(r.id.clone());
        }
        if remove && r.state.terminal() && !alive_any(&r) {
            remove_runtime(&r.paths, &r.id);
            fs::remove_dir_all(&r.paths.dir).map_err(|e| Error::io("removing", &r.paths.dir, e))?;
            removed.push(r.id.clone());
        }
    }
    Ok(json!({ "lost": lost, "removed": removed }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    Running,
    Qmp,
    Exited,
}

pub fn wait(repo: &Repo, id: &str, until: Until, timeout: Duration) -> Result<Record> {
    let started = Instant::now();
    loop {
        let r = find(repo, id)?;
        let eff = effective_state(&r);
        let done = match until {
            Until::Running => eff == SessionState::Running,
            Until::Qmp => {
                eff == SessionState::Running
                    && Qmp::connect(
                        &r.paths.qmp,
                        timeout
                            .saturating_sub(started.elapsed())
                            .clamp(Duration::from_millis(100), Duration::from_secs(1)),
                    )
                    .and_then(|mut q| q.execute("query-status", None))
                    .is_ok()
            }
            Until::Exited => eff.terminal(),
        };
        if done {
            return Ok(r);
        }
        if until != Until::Exited && eff.terminal() {
            return Err(Error::new(
                Status::GuestFailure,
                "session_ended",
                format!("session {id} ended ({eff:?}) while waiting"),
            )
            .with_details(json!({ "record": r })));
        }
        if started.elapsed() >= timeout {
            return Err(Error::timeout(
                "wait_timeout",
                format!("session {id} did not reach the state in time; it is {eff:?}"),
            )
            .with_details(json!({ "state": eff })));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_times() {
        let id = new_id().unwrap();
        check_id(&id).unwrap();
        let uid = unsafe { libc::getuid() };
        let mine = format!("/tmp/qengine-{uid}/abcdefghij");
        private_dir(Path::new(&format!("/tmp/qengine-{uid}"))).unwrap();
        assert!(runtime_ok(Path::new(&mine), "abcdefghij"));
        assert!(!runtime_ok(Path::new("/tmp/qengine-anything/abcdefghij"), "abcdefghij"));
        assert!(!runtime_ok(Path::new("/run/user/1000/qengine/abcdefghij"), "abcdefghij") || uid == 1000);
        for bad in [
            "/home/me",
            "/tmp/qengine-501/../../home/abcdefghij",
            "tmp/qengine/abcdefghij",
            "/tmp/other/abcdefghij",
        ] {
            assert!(!runtime_ok(Path::new(bad), "abcdefghij"), "{bad}");
        }
        assert!(check_id("../x").is_err());
        let t = now();
        assert_eq!(t.len(), 24);
        assert!(age_secs(&t) < 5);
        assert!(age_secs("2026-01-01T00:00:00.000Z") > 0);
    }

    #[test]
    fn forwards() {
        assert_eq!(forward_entry("tcp:8086:80").unwrap(), "tcp:127.0.0.1:8086-:80");
        assert_eq!(
            forward_entry("udp:127.0.0.1:5000:5001").unwrap(),
            "udp:127.0.0.1:5000-:5001"
        );
        let auto = forward_entry("tcp::80").unwrap();
        assert!(auto.starts_with("tcp:127.0.0.1:") && auto.ends_with("-:80") && !auto.contains(":0-"));
        for bad in [
            "tcp:80",
            "sctp:1:2",
            "tcp:1:0",
            "tcp:localhost:1:2",
            "tcp:1:2,guestfwd=x",
        ] {
            assert!(forward_entry(bad).is_err(), "{bad}");
        }
    }
}
