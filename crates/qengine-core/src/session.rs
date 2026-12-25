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

use crate::compat_record;
use crate::drive::{self, Contents, Fingerprint};
use crate::error::{Error, Result, Status};
use crate::host::Host;
use crate::hostservice;
use crate::instance::{self, Repo};
use crate::launch::{self, LaunchRequest, Virgl};
use crate::network::{self, Before, Mode, Network, Resolved};
use crate::process::{self, ProcId};
use crate::qmp::Qmp;
use crate::registry::Registry;
use crate::restore::{
    Baseline, DiskFile, DiskMode, Disks, Kind, LockMode, Operation, Reason, Restore, SnapshotMade, Space, reason,
};
use crate::store;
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
    /// Reserved by `reserve`: an ID and nothing else until `start --session`.
    Reserved,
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
    /// Seconds after start the supervisor stops the VM, client or no client.
    #[serde(default)]
    pub lease: Option<u64>,
    /// The launch profile, profile::RUNTIME_PROFILES. It sets launch settings
    /// the options above leave unset, and never anything in the guest.
    #[serde(default)]
    pub profile: Option<String>,
    /// A named layer, made or reopened.
    #[serde(default)]
    pub layer: Option<String>,
    /// A snapshot to resume a copy of.
    #[serde(default)]
    pub from: Option<String>,
    /// Seconds the application of a restored guest has to last before the
    /// session counts as running.
    #[serde(default)]
    pub observe: Option<u64>,
    /// How often to try a restore, each one recorded.
    #[serde(default)]
    pub attempts: Option<u32>,
    /// Set a restored guest's clock from the host's.
    #[serde(default)]
    pub set_clock: bool,
    /// Write the base images although layers or snapshots depend on them.
    #[serde(default)]
    pub write_base: bool,
    /// What the guest may reach. None is the default network, or for a restore
    /// or a layer what it had before.
    #[serde(default)]
    pub network: Option<Mode>,
    /// --host-service, as given.
    #[serde(default)]
    pub host_services: Vec<String>,
    /// Restore a snapshot that had host services without them.
    #[serde(default)]
    pub no_host_services: bool,
    #[serde(default)]
    pub allow_remote_host_service: bool,
    /// --drive, raw images the guest may write to.
    #[serde(default)]
    pub drives: Vec<PathBuf>,
    /// --read-only-drive.
    #[serde(default)]
    pub read_only_drives: Vec<PathBuf>,
}

/// Where what a guest writes to a drive ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writes {
    /// The image itself.
    File,
    /// An overlay kept in the session's layer.
    Layer,
    /// An overlay of the session's own, gone with it.
    Copy,
    /// QEMU's temporary files, gone with the process.
    Dropped,
    /// It writes nothing: the drive is read-only.
    #[default]
    None,
}

/// A drive of the user's as a session has it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionDrive {
    pub serial: String,
    /// The image, by its canonical path.
    pub path: PathBuf,
    /// What the guest finds the whole disk as.
    pub guest_path: String,
    pub size_bytes: u64,
    pub read_only: bool,
    pub writes: Writes,
    /// What was on it when the session started.
    #[serde(flatten)]
    pub contents: Contents,
    /// The image as it was then, for a snapshot to be held to.
    pub image: Fingerprint,
    pub device: u64,
    pub inode: u64,
    /// Whether this start put it on its layer, which is undone if the guest
    /// never runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub added: bool,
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
    /// The second QMP monitor, which the supervisor holds to follow events.
    #[serde(default)]
    pub qmp_events: PathBuf,
    /// Every QMP event, one JSON object a line, with the host's time.
    #[serde(default)]
    pub events_log: PathBuf,
    /// The guest journal as it streamed to the host, kept past the VM.
    #[serde(default)]
    pub journal_stream: PathBuf,
    /// Where QEMU writes the diagnostics port while it runs: journal_stream, or
    /// the runtime directory when the checkout's path cannot go in an option.
    #[serde(default)]
    pub diag_log: PathBuf,
    /// The session's SSH client key, known_hosts and guest host key.
    #[serde(default)]
    pub ssh: PathBuf,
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

/// How long an unused reservation lasts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    pub expires_at: String,
    pub expires_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub seconds: u64,
    pub expires_at: String,
    pub expires_unix: u64,
}

/// SSH into the guest as `access prepare` left it. Valid for the boot it names;
/// a reboot clears /run and with it the sshd this started.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Access {
    /// session_sshd: the guest's sshd started from the serial console with this
    /// session's key. existing: the guest accepted SSH before anything was started.
    pub method: String,
    pub user: String,
    pub identity: PathBuf,
    pub known_hosts: PathBuf,
    /// Whether the host key was read from the guest over serial and pinned, or
    /// accepted on first use.
    pub host_key_pinned: bool,
    pub boot_id: Option<String>,
    pub prepared_at: String,
    /// How the guest journal reaches the host: virtio (the diagnostics port,
    /// which outlives the network at shutdown), ssh (followed by the
    /// supervisor) or none.
    #[serde(default)]
    pub journal: String,
    /// The guest's network interface as `prepare` configured it over the serial
    /// console, None when the guest had a route of its own.
    #[serde(default)]
    pub nic: Option<Nic>,
}

/// An interface configured by hand in the running guest, with QEMU user
/// networking's own address for a guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nic {
    pub interface: Option<String>,
    pub address: String,
    pub gateway: String,
}

/// An application process a probe found in the unit's cgroup, by boot, PID and
/// start time in clock ticks after boot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSeen {
    pub boot_id: String,
    pub pid: i32,
    pub start_ticks: u64,
    pub exe: String,
    pub first_seen: String,
    /// Already running when the snapshot this session resumed was made.
    #[serde(default)]
    pub inherited: bool,
}

/// A guest boot seen within the session, from its kernel boot_id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Boot {
    pub boot_id: String,
    pub first_seen: String,
    /// Booted by the origin session and carried over by a restore. Two
    /// restores of one snapshot share its boot_id, so a boot is named by the
    /// session and the boot_id together.
    #[serde(default)]
    pub inherited: bool,
    #[serde(default)]
    pub origin_session: Option<String>,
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
    /// When the launch was resolved, which for a reserved session is later than
    /// its creation. None before that, and in a record from before the field.
    #[serde(default)]
    pub started_at: Option<String>,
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
    #[serde(default)]
    pub reservation: Option<Reservation>,
    #[serde(default)]
    pub lease: Option<Lease>,
    #[serde(default)]
    pub access: Option<Access>,
    #[serde(default)]
    pub boots: Vec<Boot>,
    /// The Engine processes seen, on an Engine guest.
    #[serde(default)]
    pub engines: Vec<AppSeen>,
    /// The application's processes seen, whatever the family. The same as
    /// `engines` on an Engine guest, except in a record from before this.
    #[serde(default)]
    pub applications: Vec<AppSeen>,
    /// QMP RESET events seen: guest reboots and resets.
    #[serde(default)]
    pub resets: u32,
    /// How much of serial.log there was at the last of them. What comes before
    /// it is an earlier boot's.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reset_log: u64,
    /// The data of the last QMP SHUTDOWN event, with when it arrived.
    #[serde(default)]
    pub guest_shutdown: Option<Value>,
    /// The runtime half of this session's identity, kept here and nowhere
    /// else: the qengine that started it, the launch profile, the build the
    /// instance recorded at start, and the last look at the guest's manifest,
    /// loaded mods and collector. Null for sessions from before it.
    #[serde(default)]
    pub identity: Value,
    #[serde(default)]
    pub kind: Kind,
    /// None in a record from before layers.
    #[serde(default)]
    pub disks: Option<Disks>,
    /// MONTERO_SESSION as the guest has it: this session's ID, or after a
    /// restore the origin's. Empty in a record from before it; see channel().
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub operation: Option<Operation>,
    /// An operation whose leftovers the session's disks still have: one it ended
    /// in the middle of, or one whose undoing QEMU refused.
    #[serde(default)]
    pub interrupted: Option<Operation>,
    #[serde(default)]
    pub snapshots: Vec<SnapshotMade>,
    /// What this launch allows, as launch::snapshot_support said.
    #[serde(default)]
    pub snapshot_support: Value,
    #[serde(default)]
    pub restore: Option<Restore>,
    /// What the guest may reach. The default network in a record from before it.
    #[serde(default)]
    pub network: Network,
    /// Who is sending input now.
    #[serde(default)]
    pub input: Option<crate::input::InputClaim>,
    /// Whether this session's supervisor releases what a killed input client
    /// left held. False in a record from before it could.
    #[serde(default)]
    pub input_release: bool,
    /// The user's own images it has as drives, in the order the guest has them.
    #[serde(default)]
    pub drives: Vec<SessionDrive>,
    /// What to know about them, each with a code and a message.
    #[serde(default)]
    pub drive_warnings: Vec<Value>,
    /// When the journal stream reached its cap and ended, for this QEMU's
    /// lifetime. None while it streams, and in a record from before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_cut: Option<JournalCut>,
    /// What serial.log lost to its limit. None while it is whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_cut: Option<SerialCut>,
    /// Fields a later qengine wrote. Kept, so an update by this one does not
    /// erase them.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// What was taken out of the middle of serial.log to keep it to its limit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SerialCut {
    /// The last time.
    pub at: String,
    /// In all.
    pub bytes: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Where the journal stream ended while the guest went on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalCut {
    pub at: String,
    /// The stream's size then.
    pub bytes: u64,
}

const MAX_EVENTS: usize = 64;

impl Record {
    /// The guest's channel ID, from a record of any age.
    pub fn channel(&self) -> &str {
        if !self.channel.is_empty() {
            return &self.channel;
        }
        self.identity["montero_session"].as_str().unwrap_or(&self.id)
    }

    /// The restore this session's guest is still running from: none for a
    /// boot, and none once the guest has reset, which ends everything the
    /// origin left in it. A boot seen after the inherited one shows a reset
    /// too, should QEMU's event for it have been missed.
    pub fn restored(&self) -> Option<&Restore> {
        let rebooted = self.boots.iter().any(|b| b.inherited) && self.boots.last().is_some_and(|b| !b.inherited);
        self.restore.as_ref().filter(|_| self.resets == 0 && !rebooted)
    }

    /// What the guest was when the snapshot was made, while it still runs
    /// from it.
    pub fn baseline(&self) -> Option<&Baseline> {
        self.restored().and_then(|r| r.baseline.as_ref())
    }

    /// Note a boot_id a probe saw, once per boot.
    pub fn saw_boot(&mut self, boot_id: &str) {
        if !boot_id.is_empty() && !self.boots.iter().any(|b| b.boot_id == boot_id) {
            self.boots.push(Boot {
                boot_id: boot_id.to_string(),
                first_seen: now(),
                inherited: false,
                origin_session: None,
            });
            self.event(format!("guest boot {boot_id}"));
        }
    }

    /// Note an application process a probe saw, once. Returns whether it is new.
    pub fn saw_app(&mut self, seen: &AppSeen, engine: bool, name: &str) -> bool {
        let same = |x: &AppSeen| x.boot_id == seen.boot_id && x.pid == seen.pid && x.start_ticks == seen.start_ticks;
        let known = self.app_processes().iter().any(same);
        // A record from before `applications` has its history in `engines`.
        if self.applications.len() < self.engines.len() {
            self.applications = self.engines.clone();
        }
        if engine && !self.engines.iter().any(same) {
            self.engines.push(seen.clone());
        }
        if !self.applications.iter().any(same) {
            self.applications.push(seen.clone());
        }
        if !known {
            self.event(format!("{name} pid {} seen in boot {}", seen.pid, seen.boot_id));
        }
        !known
    }

    /// Every application process seen, from a record of any age.
    pub fn app_processes(&self) -> &[AppSeen] {
        if self.applications.len() >= self.engines.len() {
            &self.applications
        } else {
            &self.engines
        }
    }

    pub fn event(&mut self, what: impl Into<String>) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(1);
        }
        self.events.push(Event {
            at: now(),
            what: what.into(),
        });
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// UTC, RFC 3339, millisecond precision.
pub fn now() -> String {
    rfc3339(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

pub fn rfc3339(d: Duration) -> String {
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

pub(crate) fn hostname() -> String {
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

/// A duration as `90`, `90s`, `15m`, `2h` or `1h30m`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let bad = || {
        Error::invalid(
            "invalid_duration",
            format!("'{s}' is not a duration such as 90s, 15m or 1h30m"),
        )
    };
    if let Ok(n) = s.parse::<u64>() {
        return Ok(Duration::from_secs(n));
    }
    let (mut total, mut num) = (0u64, String::new());
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return Err(bad()),
        };
        let n: u64 = num.parse().map_err(|_| bad())?;
        total = n.checked_mul(unit).and_then(|v| total.checked_add(v)).ok_or_else(bad)?;
        num.clear();
    }
    if !num.is_empty() || s.is_empty() {
        return Err(bad());
    }
    Ok(Duration::from_secs(total))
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

    /// Where a restore without a named layer keeps its copy of the snapshot.
    pub fn disks(&self) -> PathBuf {
        self.dir.join("disks")
    }

    /// What one attempt at a restore left.
    pub fn attempt(&self, number: u32) -> PathBuf {
        self.dir.join("attempts").join(number.to_string())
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
        let diag_log = if launch::qemu_option_path_ok(&dir.join("journal-stream.jsonl").display().to_string()) {
            dir.join("journal-stream.jsonl")
        } else {
            runtime.join("journal-stream.jsonl")
        };
        Paths {
            qmp_events: runtime.join("events.sock"),
            events_log: dir.join("qmp-events.jsonl"),
            journal_stream: dir.join("journal-stream.jsonl"),
            diag_log,
            ssh: dir.join("ssh"),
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

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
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

pub(crate) fn flock(file: &File, op: i32) -> std::io::Result<()> {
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

/// update() for one attempt at a restore. A check that outlived its attempt
/// writes nothing: the guest it looked at is gone. None is an ordinary update.
pub fn update_attempt(paths: &Paths, attempt: Option<u32>, f: impl FnOnce(&mut Record)) -> Result<Record> {
    let mut stale = false;
    let r = update(paths, |r| {
        let now = r.restore.as_ref().and_then(|v| v.attempts.last()).map(|a| a.number);
        if attempt.is_some() && attempt != now {
            stale = true;
            return;
        }
        f(r);
    })?;
    if stale {
        return Err(Error::conflict("attempt_over", "this restore attempt has ended"));
    }
    Ok(r)
}

/// The instance's lifetime lock, the same file run_instance.sh locks on Linux.
/// Exclusive for whatever writes the instance's own images: a session on them,
/// a build, a removal, run_instance.sh. Shared by sessions that only read them,
/// on a layer, on a snapshot's copy or under --ephemeral, where QEMU opens the
/// images read-only below an overlay.
pub struct InstanceLock {
    file: File,
    pub path: PathBuf,
}

/// How long an exclusive lock is tried again. Whoever asks whether a lock is
/// held takes it for a moment to find out, and is not a user of it.
const PROBE_GRACE: Duration = Duration::from_millis(300);

impl InstanceLock {
    pub fn acquire(instance_dir: &Path, mode: LockMode) -> Result<InstanceLock> {
        let path = instance_dir.join(".run.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            // A link in its place is refused, never followed.
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| Error::io("opening", &path, e))?;
        let op = match mode {
            LockMode::Exclusive => libc::LOCK_EX,
            LockMode::Shared => libc::LOCK_SH,
        };
        let until = Instant::now() + PROBE_GRACE;
        loop {
            match flock(&file, op | libc::LOCK_NB) {
                Ok(()) => return Ok(InstanceLock { file, path }),
                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    if Instant::now() >= until {
                        return Err(Error::conflict(
                            "instance_busy",
                            format!(
                                "{} is locked: a session, a build or run_instance.sh is using it",
                                instance_dir.display()
                            ),
                        ));
                    }
                }
                Err(e) => return Err(Error::io("locking", &path, e)),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether this lock is still the file at `instance_dir`'s lock path,
    /// not one a remover unlinked with an earlier directory of the name.
    pub fn is_current(&self, instance_dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (Ok(held), Ok(now)) = (
            self.file.metadata(),
            std::fs::symlink_metadata(instance_dir.join(".run.lock")),
        ) else {
            return false;
        };
        now.file_type().is_file() && held.dev() == now.dev() && held.ino() == now.ino()
    }

    /// Whether something no record explains holds the lock exclusively now,
    /// without keeping it. Asked with a shared lock, so sharing sessions never
    /// see the question. Who shares it only the records can say.
    pub fn held(instance_dir: &Path) -> bool {
        let path = instance_dir.join(".run.lock");
        let Ok(file) = File::open(&path) else { return false };
        match flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
            Ok(()) => {
                let _ = flock(&file, libc::LOCK_UN);
                false
            }
            Err(_) => true,
        }
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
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
/// Names, in the environment of a start for a caller elsewhere, the request it
/// is. In the record, a caller that lost the answer tells its own start from
/// another's of the same reservation.
pub const START_REQUEST: &str = "QENGINE_START_REQUEST";

pub struct StartRequest<'a> {
    pub repo: &'a Repo,
    pub registry: &'a Registry,
    pub host: &'a dyn Host,
    /// The instance, which may be left out when a reservation names it.
    pub instance: Option<&'a str>,
    /// A reservation from `reserve` to start under, keeping its ID.
    pub session: Option<String>,
    pub options: StartOptions,
    /// The qengine binary, run again as the supervisor.
    pub program: PathBuf,
    /// How long this call waits for the session to come up. The session itself
    /// continues past it.
    /// None for what this start can reasonably take.
    pub wait: Option<Duration>,
}

/// How long to wait for a session to run when the caller does not say: QEMU's
/// start, and for a restore all its attempts, each a copy, a load and, with
/// `observe`, access and the window. 40 MB/s is a slow disk; it is a bound for
/// a script, not a prediction.
fn default_wait(o: &StartOptions, copy_bytes: u64) -> Duration {
    if o.from.is_none() {
        return Duration::from_secs(90);
    }
    let observe = o.observe.map_or(0, |w| RESTORE_ACCESS.as_secs() + w + 30);
    let one = o.start_timeout + copy_bytes / 40_000_000 + observe;
    Duration::from_secs(one * o.attempts.unwrap_or(1).max(1) as u64 + 10)
}

fn session_env(paths: &Paths, id: &str, channel: &str, o: &StartOptions) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("QENGINE_SESSION".to_string(), id.to_string());
    env.insert("LISTEN_ADDR".into(), "127.0.0.1".into());
    env.insert("QMP_SOCKET".into(), paths.qmp.display().to_string());
    env.insert("QMP_EVENT_SOCKET".into(), paths.qmp_events.display().to_string());
    env.insert("SERIAL_SOCKET".into(), paths.serial.display().to_string());
    env.insert("SERIAL_LOG".into(), paths.serial_log.display().to_string());
    env.insert("DIAG_LOG".into(), paths.diag_log.display().to_string());
    // The session's prefix for MONTERO's channels, every session alike so a
    // ci and a ci-minimal run get the same command line. After a restore it is
    // the origin's, which the guest was booted with and its processes hold.
    env.insert("MONTERO_SESSION".into(), channel.to_string());
    if o.ephemeral {
        env.insert("SNAPSHOT".into(), "1".into());
    }
    // Emptied, so ones exported in the caller's shell cannot send a session's
    // writes to a layer it holds no lock on. start fills in its own.
    for key in ["LAYER_DIR", "LOADVM", "START_PAUSED"] {
        env.insert(key.into(), String::new());
    }
    // As are drives nobody looked at or locked.
    env.insert("EXTRA_DRIVES".into(), String::new());
    // Emptied too until the network is known; see network::env.
    env.extend(network::env(&Network::default(), None));
    if !o.forwards.is_empty() {
        env.insert("HOSTFWD".into(), o.forwards.join(" "));
    }
    env
}

/// The network a start gets and the launcher's settings for it.
fn network_for(o: &StartOptions, before: Before, paths: &Paths) -> Result<(Resolved, BTreeMap<String, String>)> {
    let r = network::resolve(o, before)?;
    let helper = match r.network.host_services.is_empty() {
        true => None,
        false => Some(hostservice::helper_path(paths)?),
    };
    let env = network::env(&r.network, helper.as_deref());
    Ok((r, env))
}

/// The network a snapshot's session had. An older qengine that made one of a
/// session of this version's did not write it down, but the session's own record
/// has it for as long as that is there.
fn origin_network(repo: &Repo, f: &store::SnapshotFile) -> Option<network::Recorded> {
    f.origin.launched_with.network.clone().or_else(|| {
        let r = read_record(&state_root(repo).join(&f.origin.session)).ok()?;
        Some(network::Recorded::from(&r.network)).filter(|n| !n.is_plain())
    })
}

/// The mode of the last session on a layer, for one that is there.
fn layer_mode(dir: &Path) -> Result<Before<'static>> {
    Ok(match dir.exists() {
        true => Before::Layer(store::LayerFile::read(dir)?.network),
        false => Before::None,
    })
}

/// The launch a session with these options and this environment asks for.
fn launch_request(
    repo: &Repo,
    caller_env: &BTreeMap<String, String>,
    options: &StartOptions,
    env: &BTreeMap<String, String>,
    ports: launch::Ports,
) -> LaunchRequest {
    let mut session_env = env.clone();
    if let Some(b) = &options.audio_backend {
        session_env.insert("AUDIODEV_BACKEND".into(), b.clone());
    }
    LaunchRequest {
        repo_root: repo.root.clone(),
        caller_env: caller_env.clone(),
        display: options.display.clone(),
        virgl: options.gl.map(|g| if g { Virgl::On } else { Virgl::Off }),
        ports,
        ask_instance_qemu: true,
        session_env,
    }
}

/// What `snapshot inspect` reports: the snapshot held to the launch these
/// options would give a restore of it, with the same defaults as `start`.
pub fn snapshot_against(
    repo: &Repo,
    registry: &Registry,
    host: &dyn Host,
    instance: &str,
    name: &str,
    caller_env: &BTreeMap<String, String>,
    mut options: StartOptions,
) -> Result<Value> {
    let dir = store::entry_dir(repo, store::What::Snapshot, instance, name)?;
    // Cheap first: a snapshot that cannot be read, or whose instance is gone,
    // has nothing to be compared.
    let cheap = store::snapshot_report(repo, instance, name, None)?;
    let Ok(file) = store::SnapshotFile::read(&dir) else {
        return Ok(cheap);
    };
    if options.display.is_none() && options.gl.is_none() {
        options.display = file.origin.launched_with.display.clone();
        options.gl = file.origin.launched_with.gl;
    }
    let id = new_id()?;
    let paths = Paths::new(&state_root(repo), &runtime_root(), &id);
    let mut env = session_env(&paths, &id, &file.channel, &options);
    if !file.drives.is_empty() {
        env.insert("EXTRA_DRIVES".into(), store::drives_env(&file.drives));
    }
    // What start would say of the network, by the same rules.
    let (net, net_problem) = match network_for(&options, Before::Snapshot(origin_network(repo, &file).as_ref()), &paths)
    {
        Ok((r, e)) => {
            env.extend(e);
            (json!(r.network), None)
        }
        Err(e) => (
            Value::Null,
            Some(json!({ "code": e.code, "message": e.message, "details": e.details })),
        ),
    };
    let report = match instance::inspect(
        repo,
        registry,
        instance,
        &launch_request(repo, caller_env, &options, &env, launch::Ports::default()),
        host,
    ) {
        Ok(r) => r,
        Err(e) if e.code == "instance_not_found" => return Ok(cheap),
        Err(e) => return Err(e),
    };
    let build_id = report.build.build_info["build_id"].as_str();
    let compared_with = json!({
        "display": options.display, "gl": options.gl, "mode": report.launch.display.mode, "network": net,
    });
    // The launch misses a drive that is gone as well, which the snapshot's own
    // report says already.
    let all = report.problems.iter().chain(&report.launch.problems);
    let mut also: Vec<_> = all.filter(|n| n.code != "drive_missing").collect();
    if report.snapshot_support.snapshots == launch::Support::Unsupported {
        also.extend(&report.snapshot_support.reasons);
    }
    let base = compat_record::base_now(&report.launch, build_id)?;
    let product = report.product.code.clone().or(report.product.builder_default.clone());
    let mut v = match compat_record::facts(&report.launch)
        .and_then(|f| compat_record::Compat::of(&report.launch, &f, build_id, product.as_deref()))
    {
        Ok(compat) => {
            let against = store::Against {
                base: &base,
                compat: &compat,
                compared_with,
            };
            store::snapshot_report(repo, instance, name, Some(&against))?
        }
        Err(e) => {
            let mut v = cheap;
            v["compared_with"] = compared_with;
            v["usable"] = json!(false);
            // A launch without one of its drives resolves to nothing, and that is
            // said above.
            let told = |p: &Vec<Value>| p.iter().any(|n| n["code"] == "drive_missing");
            if !v["problems"].as_array().is_some_and(told)
                && let Some(p) = v["problems"].as_array_mut()
            {
                p.push(json!({ "code": e.code, "message": e.message }));
            }
            v
        }
    };
    if !also.is_empty() || net_problem.is_some() {
        v["usable"] = json!(false);
        if let Some(p) = v["problems"].as_array_mut() {
            p.extend(also.iter().map(|n| json!(n)).chain(net_problem));
        }
    }
    Ok(v)
}

/// Whether a snapshot can be judged after a restore: its family's application
/// is known, it says what to compare with, and the application was running then.
fn observable(
    name: &str,
    file: &store::SnapshotFile,
    report: &instance::InstanceReport,
    registry: &crate::registry::Registry,
) -> Result<()> {
    let app = crate::guest::GuestApp {
        family: report.launch.device.value.clone(),
        arch: report.launch.arch.value.clone(),
        application: None,
    };
    if registry
        .family(&app.family, &app.arch)
        .is_none_or(|f| f.application.is_none())
    {
        app.require()?;
    }
    let Some(b) = &file.baseline else {
        return Err(Error::conflict(
            "baseline_missing",
            format!(
                "snapshot {name} has nothing to observe a restore against ({}); prepare access before creating it, or start without --observe",
                file.baseline_problem.as_deref().unwrap_or("no baseline")
            ),
        ));
    };
    match &b.app {
        Some(a) if !a.state.starts_with(['T', 't']) => Ok(()),
        a => Err(Error::conflict(
            "application_stopped",
            format!(
                "the application was {} when snapshot {name} was made; start without --observe, resume it, then use `qengine health`",
                if a.is_some() { "stopped" } else { "not running" }
            ),
        )),
    }
}

/// Refuse a launch whose state QEMU cannot save or load again.
pub fn unsupported(s: &launch::SnapshotSupport) -> Result<()> {
    if s.snapshots != launch::Support::Unsupported {
        return Ok(());
    }
    let why: Vec<&str> = s.reasons.iter().map(|n| n.message.as_str()).collect();
    Err(Error::unsupported(
        "snapshot_unsupported",
        format!("no snapshots with this launch: {}", why.join("; ")),
    )
    .with_details(json!({ "reasons": s.reasons })))
}

/// A free loopback TCP port above VNC's base, so it can be a display too.
fn free_port(claimed: &[(String, u16)], taken: &[u16]) -> Result<u16> {
    for _ in 0..200 {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| Error::conflict("port_unavailable", format!("no free port: {e}")))?
            .port();
        if port > 5900 && !taken.contains(&port) && !claimed.iter().any(|(p, n)| p == "tcp" && *n == port) {
            return Ok(port);
        }
    }
    Err(Error::conflict("port_unavailable", "found no free loopback port"))
}

/// Check a layer about to be booted again with these drives, which is this
/// start's by now.
fn reopen_layer(
    state_root: &Path,
    dir: &Path,
    name: &str,
    report: &instance::InstanceReport,
    build_id: Option<&str>,
    drives: &[Attached],
) -> Result<()> {
    let file = store::LayerFile::read(dir)?;
    file.whole()?;
    if file.state != store::LayerState::Ready {
        return Err(Error::conflict(
            "layer_incomplete",
            format!("a restore into layer {name} never finished; remove it, or restore into it again with --from"),
        ));
    }
    let changed = file
        .base
        .differences(&compat_record::base_of(&report.launch, build_id)?);
    if !changed.is_empty() {
        return Err(compat_record::base_changed(name, &changed));
    }
    for a in drives {
        store::reopen_drive(&file, &a.stored)?;
    }
    // A session that ended while a snapshot was being made leaves the state in
    // the overlays, and killed in the middle of it, clusters nothing refers to.
    // A record that is gone cannot say, and looking costs little.
    let last = file.last_session.as_ref().map(|s| read_record(&state_root.join(s)));
    let interrupted = last.as_ref().is_some_and(|r| {
        r.as_ref()
            .map_or(true, |r| r.operation.is_some() || r.interrupted.is_some())
    });
    // qemu-img opens the image under an overlay too, so those of the drives that
    // are not attached now wait until they are, and are looked at then whatever
    // became of the last session, which did not have them.
    let role = |d: &store::StoredDrive| drive::role_of(&d.serial);
    let away = |s: &store::StoredDisk| {
        file.drives.iter().any(|d| role(d) == s.role) && !drives.iter().any(|a| role(&a.stored) == s.role)
    };
    let back = |s: &store::StoredDisk| {
        file.drives.iter().any(|d| {
            role(d) == s.role && !matches!(&last, Some(Ok(r)) if r.drives.iter().any(|had| had.serial == d.serial))
        })
    };
    let here = file.disks.iter().filter(|s| !away(s)).cloned();
    let (returning, kept): (Vec<_>, Vec<_>) = here.partition(back);
    let qemu_img = store::qemu_img(&report.launch)?;
    store::drop_snapshots(&qemu_img, dir, &kept, interrupted)?;
    store::drop_snapshots(&qemu_img, dir, &returning, true)?;
    Ok(())
}

/// Make way for a restore into a layer whose last restore never finished. Any
/// other stays, one that cannot be read too: it may be a later qengine's.
fn replace_unfinished(repo: &Repo, instance: &str, name: &str, dir: &Path) -> Result<()> {
    let exists = || {
        Error::conflict(
            "layer_exists",
            format!("{instance} already has a layer {name}; --from needs a new one"),
        )
        .with_details(json!({ "layer": name }))
    };
    let lock = store::lock_entry(repo, store::What::Layer, instance, name, true)
        .map_err(|e| if e.code == "layer_busy" { exists() } else { e })?;
    if !store::LayerFile::says_restoring(dir)? {
        return Err(exists());
    }
    store::remove_locked(repo, store::What::Layer, instance, name, lock).map(|_| ())
}

/// Take the drives this start put on a layer off it again, when the guest never
/// ran: else their images would have a dependent that nobody ever wrote. The
/// caller says so and holds the layer, and without its lock they stay.
fn take_back_drives(r: &Record, lock: Option<&store::EntryLock>) {
    let dir = r.disks.as_ref().and_then(|d| d.directory.as_ref());
    if let (Some(dir), Some(_)) = (dir, lock) {
        for d in r.drives.iter().filter(|d| d.added) {
            let _ = store::drop_drive_locked(dir, &d.serial);
        }
    }
}

/// Take away what a session wrote to that nothing keeps: its copy, or the layer
/// of a restore that never ran. `lock` is the caller's own hold on it; without
/// one it is taken here, and what somebody else holds stays.
fn abandon_disks(repo: &Repo, r: &Record, lock: Option<store::EntryLock>) {
    let Some(d) = &r.disks else { return };
    match (&d.mode, &d.layer, &d.directory) {
        (DiskMode::Copy, _, Some(dir)) => {
            if let Some(lock) = lock.or_else(|| store::lock_dir(dir, true).ok()) {
                let _ = store::delete_locked(dir, lock);
            }
        }
        (DiskMode::Layer, Some(name), _) if r.kind == Kind::Restore && d.layer_created => {
            let _ = match lock {
                Some(l) => store::remove_locked(repo, store::What::Layer, &r.instance, name, l),
                None => store::remove(repo, store::What::Layer, &r.instance, name),
            };
        }
        _ => {}
    }
}

/// Sessions on this host that have an instance or are about to. A reservation
/// holds nothing, and may never be started.
pub fn active_for(state_root: &Path, instance_dir: &Path) -> Vec<String> {
    list_records(state_root)
        .into_iter()
        .filter(|r| r.instance_dir == instance_dir)
        .filter(|r| r.state != SessionState::Reserved && !effective_state(r).terminal())
        .map(|r| r.id)
        .collect()
}

/// Remove reservations that expired unused. Each is decided again under its
/// record lock, so one that `start` is taking up at this moment is left alone.
pub fn sweep_reservations(state_root: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    let now = unix_now();
    for r in list_records(state_root) {
        if r.state != SessionState::Reserved || r.reservation.as_ref().is_none_or(|v| v.expires_unix > now) {
            continue;
        }
        let Ok(lock) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&r.paths.lock)
        else {
            continue;
        };
        if flock(&lock, libc::LOCK_EX).is_err() {
            continue;
        }
        if let Ok(cur) = read_record(&r.paths.dir)
            && cur.state == SessionState::Reserved
            && cur.reservation.as_ref().is_some_and(|v| v.expires_unix <= now)
            && fs::remove_dir_all(&r.paths.dir).is_ok()
        {
            removed.push(r.id.clone());
        }
    }
    removed
}

/// Remove a reservation nobody has taken up or stopped, for whoever made it and
/// will not use it. Decided under the record's lock: another start may have the
/// session by now, and then it is that one's.
pub fn release_reservation(repo: &Repo, id: &str) -> bool {
    let Ok(r) = find(repo, id) else { return false };
    let Ok(lock) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&r.paths.lock)
    else {
        return false;
    };
    flock(&lock, libc::LOCK_EX).is_ok()
        && read_record(&r.paths.dir)
            .is_ok_and(|cur| cur.state == SessionState::Reserved && cur.stop_requested_at.is_none())
        && fs::remove_dir_all(&r.paths.dir).is_ok()
}

/// Reserve a session ID for an instance before anything launches, so a caller
/// holds a handle to stop, inspect or collect from whatever happens next. A
/// reservation locks nothing; `start --session` takes the instance lock.
pub fn reserve(repo: &Repo, instance: &str, ttl: Duration) -> Result<Record> {
    instance::check_name(instance)?;
    let dir = repo.instances_dir().join(instance);
    if !dir.join("instance.env").is_file() {
        return Err(Error::invalid(
            "instance_not_found",
            format!("no instance {instance} under {}", repo.instances_dir().display()),
        ));
    }
    let state = state_root(repo);
    sweep_reservations(&state);
    sweep_copies(&state);
    let id = new_id()?;
    let paths = Paths::new(&state, &runtime_root(), &id);
    private_dir(&state)?;
    private_dir(&paths.dir)?;
    let now_s = now();
    let expires_unix = unix_now() + ttl.as_secs();
    let mut record = Record {
        record_version: RECORD_VERSION,
        id: id.clone(),
        instance: instance.to_string(),
        instance_dir: std::path::absolute(&dir).unwrap_or(dir),
        repo_root: repo.root.clone(),
        state: SessionState::Reserved,
        created_at: now_s.clone(),
        started_at: None,
        updated_at: now_s,
        host: json!({ "hostname": hostname() }),
        options: StartOptions::default(),
        session_env: BTreeMap::new(),
        summary: Value::Null,
        endpoints: Value::Null,
        paths: paths.clone(),
        launch: Value::Null,
        supervisor: None,
        qemu: None,
        accel_actual: None,
        qemu_version: None,
        stop_requested_at: None,
        exit: None,
        failure: None,
        events: Vec::new(),
        reservation: Some(Reservation {
            expires_at: rfc3339(Duration::from_secs(expires_unix)),
            expires_unix,
        }),
        lease: None,
        access: None,
        boots: Vec::new(),
        engines: Vec::new(),
        applications: Vec::new(),
        resets: 0,
        reset_log: 0,
        guest_shutdown: None,
        identity: Value::Null,
        kind: Kind::Boot,
        disks: None,
        channel: String::new(),
        operation: None,
        interrupted: None,
        snapshots: Vec::new(),
        snapshot_support: Value::Null,
        restore: None,
        network: Default::default(),
        input: None,
        input_release: false,
        drives: Vec::new(),
        drive_warnings: Vec::new(),
        journal_cut: None,
        serial_cut: None,
        extra: BTreeMap::new(),
    };
    record.event("reserved");
    write_atomic(
        &paths.record,
        &serde_json::to_vec_pretty(&record).expect("records serialize"),
    )?;
    Ok(record)
}

/// The reservation `start --session` takes up, or why it cannot.
fn reservation_for_start(repo: &Repo, id: &str, instance: Option<&str>) -> Result<Record> {
    sweep_reservations(&state_root(repo));
    let r = find(repo, id)?;
    if r.stop_requested_at.is_some() || r.state != SessionState::Reserved {
        return Err(Error::conflict(
            if r.stop_requested_at.is_some() {
                "session_stopped"
            } else {
                "session_already_started"
            },
            format!(
                "session {id} is {:?}{}; reserve a new one",
                effective_state(&r),
                if r.stop_requested_at.is_some() {
                    " and was stopped"
                } else {
                    ""
                }
            ),
        )
        .with_details(json!({ "session": id })));
    }
    if r.reservation.as_ref().is_some_and(|v| v.expires_unix <= unix_now()) {
        return Err(Error::conflict(
            "reservation_expired",
            format!("reservation {id} expired unused"),
        ));
    }
    if let Some(name) = instance
        && name != r.instance
    {
        return Err(Error::invalid(
            "reservation_mismatch",
            format!("session {id} was reserved for {}, not {name}", r.instance),
        ));
    }
    Ok(r)
}

/// Held by a start from choosing its ports until its record says which, so two
/// cannot choose the same, count the same free space or see each other's copy
/// half made, and by a snapshot while it checks for space and claims it. Per user, since sessions of different state directories share the
/// host's ports.
pub(crate) struct StartLock {
    _file: File,
}

impl StartLock {
    pub(crate) fn acquire() -> Result<StartLock> {
        let root = runtime_root();
        private_dir(&root)?;
        let path = root.join("start.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| Error::io("opening", &path, e))?;
        flock(&file, libc::LOCK_EX).map_err(|e| Error::io("locking", &path, e))?;
        Ok(StartLock { _file: file })
    }
}

/// The host ports live sessions have, or are about to have: one that is still
/// copying a snapshot has bound none of its own yet.
fn claimed_ports(state_root: &Path) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for r in list_records(state_root) {
        if effective_state(&r).terminal() {
            continue;
        }
        for kind in ["ssh", "vnc", "engine_vnc"] {
            if let Some(p) = r.endpoints[kind]
                .as_str()
                .and_then(|e| e.rsplit(':').next())
                .and_then(|p| p.parse().ok())
            {
                out.push(("tcp".to_string(), p));
            }
        }
        for f in r.endpoints["forwards"].as_array().into_iter().flatten() {
            if let (Some(proto), Some(p)) = (f["protocol"].as_str(), f["host_port"].as_u64()) {
                out.push((proto.to_string(), p as u16));
            }
        }
    }
    out
}

/// The code of the last restore attempt that failed.
fn last_reason(r: &Record) -> Value {
    json!(
        r.restore
            .as_ref()
            .and_then(|v| v.attempts.last())
            .and_then(|a| a.reason.as_ref())
            .map(|v| &v.code)
    )
}

/// Options that contradict each other, before anything is read.
fn check_options(o: &StartOptions) -> Result<()> {
    let bad = |m: &str| Err(Error::invalid("invalid_arguments", m));
    let drives = o.drives.len() + o.read_only_drives.len();
    if drives > 0 && o.from.is_some() {
        return bad(
            "a snapshot brings its own drives, the ones its guest had; --from goes with neither --drive nor --read-only-drive",
        );
    }
    if drives > drive::MAX {
        return Err(Error::invalid(
            "invalid_arguments",
            format!("{drives} drives were given, and {} is the most", drive::MAX),
        ));
    }
    if o.ephemeral && (o.layer.is_some() || o.from.is_some() || o.write_base) {
        return bad("--ephemeral keeps nothing; it goes with neither --layer, --from nor --write-base");
    }
    if o.write_base && (o.layer.is_some() || o.from.is_some()) {
        return bad("--write-base is for a start on the instance's own images");
    }
    if o.from.is_none() && (o.observe.is_some() || o.attempts.is_some() || o.set_clock) {
        return bad("--observe, --attempts and --set-clock need --from");
    }
    if o.attempts.is_some_and(|n| !(1..=20).contains(&n)) {
        return bad("--attempts takes 1 to 20");
    }
    if o.attempts.is_some_and(|n| n > 1) && o.observe.is_none() {
        return bad("--attempts needs --observe, which is what an attempt can fail");
    }
    if o.observe.is_some_and(|n| !(1..=3600).contains(&n)) {
        return bad("--observe takes 1 to 3600 seconds");
    }
    if let Some(n) = &o.layer {
        store::check_name(store::What::Layer, n)?;
    }
    if let Some(n) = &o.from {
        store::check_name(store::What::Snapshot, n)?;
    }
    Ok(())
}

/// Refuse a resolved launch a session cannot have.
fn vet(name: &str, report: &instance::InstanceReport, options: &StartOptions) -> Result<()> {
    // The overlays of a restore are copied later, by the supervisor.
    let later = |n: &&launch::Note| !(options.from.is_some() && n.code == "overlay_missing");
    let launch_problems: Vec<&launch::Note> = report.launch.problems.iter().filter(later).collect();
    if !report.launchable_here && !(report.problems.is_empty() && launch_problems.is_empty()) {
        let reasons: Vec<&str> = report
            .problems
            .iter()
            .chain(launch_problems.iter().copied())
            .map(|n| n.message.as_str())
            .collect();
        return Err(Error::invalid(
            "instance_not_launchable",
            format!("{name} cannot start: {}", reasons.join("; ")),
        )
        .with_details(
            json!({ "state": report.state, "problems": report.problems, "launch_problems": launch_problems }),
        ));
    }
    // ACCEL may carry the accelerator's options, as tcg,thread=multi does; the
    // requirement names the accelerator, which QMP later reports bare.
    if let Some(want) = &options.require_accel
        && report.launch.qemu.accel.value.split(',').next() != Some(want.as_str())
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
    if options.ephemeral && !report.launch.snapshot {
        return Err(Error::internal(
            "snapshot_not_planned",
            "ephemeral start resolved without -snapshot",
        ));
    }
    if (options.layer.is_some() || options.from.is_some()) && report.launch.snapshot {
        return Err(Error::invalid(
            "invalid_arguments",
            "SNAPSHOT=1 is set, which keeps nothing; unset it for --layer or --from",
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
    Ok(())
}

/// Whether the instance's udev rules let its application see drives added for a
/// run: those built since they do say so.
fn drives_offered(report: &instance::InstanceReport) -> bool {
    (report.config.iter()).any(|k| k.key == "DRIVES_OFFERED" && k.value.as_deref() == Some("1"))
}

/// A snapshot a start is about to resume, read and locked.
struct From {
    file: store::SnapshotFile,
    dir: PathBuf,
    lock: store::EntryLock,
}

/// Refuse a snapshot this launch cannot resume, before anything is made.
fn vet_snapshot(
    name: &str,
    file: &store::SnapshotFile,
    report: &instance::InstanceReport,
    facts: &compat_record::Facts,
) -> Result<()> {
    let build_id = report.build.build_info["build_id"].as_str();
    let product = report.product.code.clone().or(report.product.builder_default.clone());
    let now = compat_record::Compat::of(&report.launch, facts, build_id, product.as_deref())?;
    let mut mismatches = compat_record::compare(&file.compat, &now);
    mismatches.extend(
        file.base
            .differences(&compat_record::base_of(&report.launch, build_id)?),
    );
    if mismatches.is_empty() {
        return Ok(());
    }
    Err(compat_record::incompatible(
        name,
        &mismatches,
        &file.origin.launched_with,
    ))
}

impl SessionDrive {
    /// As a layer or a snapshot keeps it.
    pub fn stored(&self) -> store::StoredDrive {
        store::StoredDrive {
            serial: self.serial.clone(),
            path: self.path.clone(),
            read_only: self.read_only,
            image: self.image.clone(),
            ..Default::default()
        }
    }
}

/// The drives of a start: opened once, and everything after asked of what was
/// opened rather than of the path.
struct Drives {
    /// Whether the guest writes to the images themselves.
    direct: bool,
    all: Vec<Attached>,
}

struct Attached {
    image: drive::Image,
    stored: store::StoredDrive,
}

impl Drives {
    /// Open what the options or the snapshot name, and refuse what no guest may
    /// have. Nothing is locked or made yet.
    fn open(repo: &Repo, state: &Path, o: &StartOptions, from: Option<&store::SnapshotFile>) -> Result<Drives> {
        let direct = !o.ephemeral && o.layer.is_none() && o.from.is_none();
        let wanted: Vec<(PathBuf, bool)> = match from {
            Some(f) => f.drives.iter().map(|d| (d.path.clone(), d.read_only)).collect(),
            None => (o.drives.iter().map(|p| (p.clone(), false)))
                .chain(o.read_only_drives.iter().map(|p| (p.clone(), true)))
                .collect(),
        };
        let mut all: Vec<Attached> = Vec::new();
        for (path, read_only) in wanted {
            let image = drive::open(&path, direct && !read_only)?;
            if let Some(a) = all
                .iter()
                .find(|a| (a.image.dev, a.image.ino) == (image.dev, image.ino))
            {
                return Err(Error::invalid(
                    "invalid_arguments",
                    format!("{} was given twice, once as {}", path.display(), a.image.path.display()),
                ));
            }
            drive::refuse_instance_disk(repo, state, &image)?;
            all.push(Attached {
                stored: store::StoredDrive {
                    serial: image.serial.clone(),
                    path: image.path.clone(),
                    read_only,
                    ..Default::default()
                },
                image,
            });
        }
        Ok(Drives { direct, all })
    }

    fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    fn env(&self) -> String {
        store::drives_env(self.all.iter().map(|a| &a.stored))
    }

    /// The guest finds its own disks by filesystem and partition IDs, so a copy
    /// of one of them on a drive could be mounted in its place, or be formatted
    /// by the units that prepare it.
    fn refuse_shared_ids(&self, plan: &launch::LaunchPlan) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        let mut all: Vec<(String, Contents)> = Vec::new();
        for d in &plan.disks {
            let contents = fs::File::open(&d.path.value)
                .and_then(|f| drive::probe(&f))
                .map_err(|e| Error::io("reading", Path::new(&d.path.value), e))?;
            all.push((format!("the instance's {} disk", d.role), contents));
        }
        all.extend((self.all.iter()).map(|a| (a.image.path.display().to_string(), a.image.contents.clone())));
        drive::refuse_shared_ids(&all)
    }

    /// Take each image for as long as the guest may use it, and only then look
    /// at what it is: alone when the guest writes to it, else beside others that
    /// only read it.
    fn lock(&mut self, repo: &Repo, state: &Path, id: &str) -> Result<()> {
        for a in &mut self.all {
            let writes = self.direct && !a.stored.read_only;
            a.image.lock(writes).map_err(|e| {
                let sessions: Vec<String> = list_records(state)
                    .into_iter()
                    .filter(|r| r.id != id && !effective_state(r).terminal())
                    .filter(|r| (r.drives.iter()).any(|d| (d.device, d.inode) == (a.image.dev, a.image.ino)))
                    .map(|r| r.id)
                    .collect();
                match e.code == "drive_busy" {
                    true => e.with_details(json!({ "path": a.stored.path, "sessions": sessions })),
                    false => e,
                }
            })?;
            if !a.image.is_current() {
                return Err(Error::conflict(
                    "drive_swapped",
                    format!(
                        "{} was replaced by another file while it was being opened",
                        a.stored.path.display()
                    ),
                ));
            }
            a.stored.image = a.image.fingerprint()?;
            a.image.recheck(writes)?;
            if writes {
                let on_it = store::drive_dependents(repo, &a.image, &a.stored.image)?;
                if !on_it.is_empty() {
                    return Err(Error::conflict(
                        "dependents_exist",
                        format!(
                            "{} lies under {}, which a guest that writes to it would make unusable; attach it with --layer or --ephemeral, or let go of it with `qengine layer drop-drive`",
                            a.stored.path.display(),
                            on_it.names().join(", ")
                        ),
                    )
                    .with_details(json!({
                        "path": a.stored.path, "layers": on_it.layers, "snapshots": on_it.snapshots,
                    })));
                }
            }
        }
        Ok(())
    }

    /// The session's record of them.
    fn report(&self, mode: DiskMode, added: &[String]) -> Vec<SessionDrive> {
        self.all
            .iter()
            .map(|a| SessionDrive {
                serial: a.stored.serial.clone(),
                path: a.stored.path.clone(),
                guest_path: format!("/dev/disk/by-id/virtio-{}", a.stored.serial),
                size_bytes: a.image.size,
                read_only: a.stored.read_only,
                writes: match mode {
                    _ if a.stored.read_only => Writes::None,
                    DiskMode::Base => Writes::File,
                    DiskMode::Ephemeral => Writes::Dropped,
                    DiskMode::Layer => Writes::Layer,
                    DiskMode::Copy => Writes::Copy,
                },
                contents: a.image.contents.clone(),
                image: a.stored.image.clone(),
                device: a.image.dev,
                inode: a.image.ino,
                added: added.contains(&a.stored.serial),
            })
            .collect()
    }
}

/// Whether the images of a session's drives are still what it started with. The
/// lock keeps other sessions off them, and nobody who mounts one or copies over
/// it. They are returned locked, beside the session, so that when it ends no
/// other can write to one before the caller has recorded what lies on it.
pub fn drives_unchanged(r: &Record) -> Result<Vec<drive::Image>> {
    let mut held = Vec::new();
    for d in &r.drives {
        let mut now = drive::open(&d.path, false)?;
        now.lock(false)?;
        if (now.dev, now.ino) != (d.device, d.inode) {
            return Err(Error::conflict(
                "drive_swapped",
                format!("{} is another file than session {} has", d.path.display(), r.id),
            ));
        }
        d.stored()
            .unchanged(&now.fingerprint()?, &format!("session {}", r.id))?;
        held.push(now);
    }
    Ok(held)
}

/// The overlays a start writes to, held from here on, and removed again unless
/// the session takes them over when the start made them.
struct Held<'a> {
    repo: &'a Repo,
    instance: &'a str,
    dir: PathBuf,
    /// None once passed on.
    lock: Option<store::EntryLock>,
    made: Option<Made>,
    /// Drives this start put on the layer.
    added: Vec<String>,
}

/// What a start made and has to take back when it fails.
enum Made {
    Layer(String),
    Copy,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if self.lock.is_some() && self.made.is_none() {
            // Else the images would have a dependent that no guest ever wrote.
            for serial in &self.added {
                let _ = store::drop_drive_locked(&self.dir, serial);
            }
        }
        let (Some(made), Some(lock)) = (self.made.take(), self.lock.take()) else {
            return;
        };
        let _ = match made {
            Made::Layer(n) => store::remove_locked(self.repo, store::What::Layer, self.instance, &n, lock).map(|_| ()),
            Made::Copy => store::delete_locked(&self.dir, lock),
        };
    }
}

/// The directories of a session that has no record yet, removed again unless it
/// gets one.
struct MadeDirs<'a> {
    paths: &'a Paths,
    id: &'a str,
    keep: bool,
}

impl Drop for MadeDirs<'_> {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = fs::remove_dir_all(&self.paths.tmp);
        remove_runtime(self.paths, self.id);
        // Only an empty one: a reserved session's holds its record.
        let _ = fs::remove_dir(&self.paths.dir);
    }
}

pub fn start(mut req: StartRequest) -> Result<Record> {
    crate::profile::apply_runtime(&mut req.options)?;
    check_options(&req.options)?;
    let reserved = match &req.session {
        Some(id) => Some(reservation_for_start(req.repo, id, req.instance)?),
        None => None,
    };
    let instance_name = match (&reserved, req.instance) {
        (Some(r), _) => r.instance.clone(),
        (None, Some(n)) => n.to_string(),
        (None, None) => {
            return Err(Error::invalid(
                "invalid_arguments",
                "name an instance or pass --session with a reservation",
            ));
        }
    };
    instance::check_name(&instance_name)?;
    let id = match &reserved {
        Some(r) => r.id.clone(),
        None => new_id()?,
    };
    let state = state_root(req.repo);
    let paths = Paths::new(&state, &runtime_root(), &id);
    sweep_copies(&state);
    if req.options.layer.is_some() || req.options.from.is_some() {
        store::sweep_partials(req.repo);
    }

    // The snapshot first: its guest already has a display, so a caller who
    // names none gets that one rather than the instance's.
    let snapshot_name = req.options.from.clone();
    let early = match &snapshot_name {
        Some(n) => {
            let dir = store::entry_dir(req.repo, store::What::Snapshot, &instance_name, n)?;
            if !dir.is_dir() {
                return Err(store::not_found(store::What::Snapshot, &instance_name, n));
            }
            let file = store::SnapshotFile::read(&dir)?;
            if req.options.display.is_none() && req.options.gl.is_none() {
                req.options.display = file.origin.launched_with.display.clone();
                req.options.gl = file.origin.launched_with.gl;
            }
            Some(file)
        }
        None => None,
    };
    let channel = early.as_ref().map_or_else(|| id.clone(), |f| f.channel.clone());

    let mut drives = Drives::open(req.repo, &state, &req.options, early.as_ref())?;

    // Forwards that name their host port are fixed now, and those that leave it
    // open once nothing else is choosing one.
    let specs = req.options.forwards.clone();
    req.options.forwards = specs.iter().map(|f| forward_entry(f)).collect::<Result<_>>()?;
    let mut env = session_env(&paths, &id, &channel, &req.options);
    let layer_dir = req
        .options
        .layer
        .as_ref()
        .map(|n| store::entry_dir(req.repo, store::What::Layer, &instance_name, n))
        .transpose()?;
    let origin = early.as_ref().and_then(|f| origin_network(req.repo, f));
    let before = match (&early, &layer_dir) {
        (Some(_), _) => Before::Snapshot(origin.as_ref()),
        (None, Some(d)) => layer_mode(d)?,
        (None, None) => Before::None,
    };
    let (mut net, net_env) = network_for(&req.options, before, &paths)?;
    env.extend(net_env);
    if !drives.is_empty() {
        env.insert("EXTRA_DRIVES".into(), drives.env());
    }

    // Resolve first. Nothing is created or locked for a launch that cannot work.
    let caller_env: BTreeMap<String, String> = std::env::vars().collect();
    let resolve = |options: &StartOptions, env: &BTreeMap<String, String>, ports: launch::Ports| {
        instance::inspect(
            req.repo,
            req.registry,
            &instance_name,
            &launch_request(req.repo, &caller_env, options, env, ports),
            req.host,
        )
    };
    let mut report = resolve(&req.options, &env, launch::Ports::default())?;
    // The boot profile is headless: a mode that would open a window on this
    // host gets its VNC counterpart, unless the caller chose a display.
    if let Some(mode) = crate::profile::boot_display(&req.options, &report.launch.display.requested.value) {
        req.options.display = Some(mode);
        report = resolve(&req.options, &env, launch::Ports::default())?;
    }
    vet(&instance_name, &report, &req.options)?;
    if let (Some(n), Some(file), Some(_)) = (&snapshot_name, &early, req.options.observe) {
        observable(n, file, &report, req.registry)?;
    }
    let mut facts = None;
    if snapshot_name.is_some() {
        unsupported(&report.snapshot_support)?;
        // Hashing the kernels and QEMU takes a moment, so before any lock that
        // another start waits for.
        facts = Some((
            compat_record::sources(&report.launch)?,
            compat_record::facts(&report.launch)?,
        ));
    }

    let mode = if req.options.ephemeral || req.options.layer.is_some() || snapshot_name.is_some() {
        LockMode::Shared
    } else {
        LockMode::Exclusive
    };
    let lock = InstanceLock::acquire(&report.directory, mode).or_else(|e| {
        if e.code != "instance_busy" {
            return Err(e);
        }
        // A start that won the lock a moment ago writes its record just after;
        // give it that moment so the refusal can name the session.
        let until = Instant::now() + Duration::from_secs(1);
        let mut active = active_for(&state, &report.directory);
        let mut builds = crate::build::active_for(req.repo, &report.directory);
        while active.is_empty() && builds.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            // Nothing says who had it, so it may have been nobody for long.
            if let Ok(lock) = InstanceLock::acquire(&report.directory, mode) {
                return Ok(lock);
            }
            active = active_for(&state, &report.directory);
            builds = crate::build::active_for(req.repo, &report.directory);
        }
        Err(e.with_details(json!({ "sessions": active, "builds": builds })))
    })?;
    if !lock.is_current(&report.directory) {
        return Err(Error::conflict(
            "instance_busy",
            format!("{instance_name} was removed while it was being locked"),
        ));
    }
    // Again now that nothing can rebuild the instance: a build may have ended
    // since, and a layer must not be recorded over its new disks with the old
    // build's ID. Whatever was concluded from the first look is concluded again
    // from this one.
    let report = resolve(&req.options, &env, launch::Ports::default())?;
    vet(&instance_name, &report, &req.options)?;
    let writes_base = mode == LockMode::Exclusive && !report.launch.snapshot;
    if writes_base && !req.options.write_base {
        let base = compat_record::base_of(&report.launch, report.build.build_info["build_id"].as_str())?;
        store::dependents(req.repo, &instance_name, Some(&base))?.refuse(
            &instance_name,
            "a session that writes its images would make them unusable; use --ephemeral or --layer, or --write-base to do it anyway",
        )?;
    }

    // Read again once locked, since it may have been replaced meanwhile.
    let from = match &snapshot_name {
        Some(n) => {
            let lock = store::lock_entry(req.repo, store::What::Snapshot, &instance_name, n, false)?;
            let dir = store::entry_dir(req.repo, store::What::Snapshot, &instance_name, n)?;
            let file = store::SnapshotFile::read(&dir)?;
            file.whole()?;
            if early.as_ref().is_some_and(|e| e.tag != file.tag) {
                return Err(Error::conflict(
                    "snapshot_busy",
                    format!("snapshot {n} was replaced while it was being read; try again"),
                ));
            }
            Some(From { file, dir, lock })
        }
        None => None,
    };

    drives.lock(req.repo, &state, &id)?;
    drives.refuse_shared_ids(&report.launch)?;
    if let Some(f) = &from {
        // Its overlays and its guest's memory belong to what was in the images.
        for (a, was) in drives.all.iter().zip(&f.file.drives) {
            if a.stored.serial != was.serial {
                return Err(Error::conflict(
                    "drive_changed",
                    format!(
                        "{} leads somewhere else than when the snapshot was made",
                        was.path.display()
                    ),
                ));
            }
            was.unchanged(&a.stored.image, &format!("snapshot {}", f.file.name))?;
        }
    }

    // Before the lock other starts wait for, since a look can take a second. A
    // service may well be started later, so none that is missing is refused.
    let listening: Vec<bool> = net.network.host_services.iter().map(hostservice::probe).collect();

    let starting = StartLock::acquire()?;
    // Another start may have taken the reservation up since, and holds this
    // lock until its record says so. From here on the session's directories are
    // this one's to make, and to remove when it is refused.
    if reserved.is_some() {
        reservation_for_start(req.repo, &id, req.instance)?;
    }
    let shared_with: Vec<String> = active_for(&state, &report.directory)
        .into_iter()
        .filter(|s| *s != id)
        .collect();
    let claimed = claimed_ports(&state);
    let free = |proto: &str, addr: &str, port: u16| {
        !claimed.iter().any(|(p, n)| p == proto && *n == port)
            && if proto == "udp" {
                udp_free(addr, port)
            } else {
                tcp_free(addr, port)
            }
    };
    // Forwards whose host port was left open.
    for (spec, entry) in specs.iter().zip(req.options.forwards.iter_mut()) {
        for _ in 0..50 {
            let f = launch::parse_hostfwd(entry).ok_or_else(|| Error::internal("invalid_forward", entry.clone()))?;
            if free(&f.protocol, &f.host_address, f.host_port) || forward_entry(spec)? == *entry {
                break;
            }
            *entry = forward_entry(spec)?;
        }
    }
    let mut ports = launch::Ports::default();
    let mut allocated = Vec::new();
    if mode == LockMode::Shared && !shared_with.is_empty() {
        // The instance's own ports go to whoever came first. Beside a neighbour
        // on the same instance any that is taken moves, whoever has it, since
        // the caller reads the endpoints then anyway. Alone, it is refused below.
        let mut taken: Vec<u16> = req
            .options
            .forwards
            .iter()
            .filter_map(|f| launch::parse_hostfwd(f))
            .map(|f| f.host_port)
            .collect();
        for l in &report.launch.listeners {
            let Some(port) = l.port else { continue };
            if !matches!(l.kind, "ssh" | "qemu_vnc" | "engine_vnc") || free("tcp", &l.address, port) {
                continue;
            }
            let new = free_port(&claimed, &taken)?;
            taken.push(new);
            match l.kind {
                "ssh" => ports.ssh = Some(new),
                "qemu_vnc" => ports.vnc_display = Some(new - 5900),
                _ => ports.engine_vnc = Some(new),
            }
            allocated.push(if l.kind == "qemu_vnc" { "vnc" } else { l.kind });
        }
    }

    // The disks: where they will be, then everything that can refuse them, and
    // only then anything on disk.
    let mut held: Option<Held> = None;
    let mut layer_created = false;
    let mut space = Space::default();
    let build_id = report.build.build_info["build_id"].as_str().map(str::to_string);
    if let (Some(dir), None) = (&layer_dir, &from) {
        let name = req.options.layer.as_deref().unwrap_or_default();
        if dir.exists() {
            let l = store::lock_entry(req.repo, store::What::Layer, &instance_name, name, true)?;
            reopen_layer(&state, dir, name, &report, build_id.as_deref(), &drives.all)?;
            // Again now that it is held: another session may have been on it
            // since, isolated.
            let net_env;
            (net, net_env) = network_for(&req.options, layer_mode(dir)?, &paths)?;
            env.extend(net_env);
            held = Some(Held {
                repo: req.repo,
                instance: &instance_name,
                dir: dir.clone(),
                lock: Some(l),
                made: None,
                added: Vec::new(),
            });
            let h = held.as_mut().expect("just set");
            let qemu_img = store::qemu_img(&report.launch)?;
            for a in drives.all.iter().filter(|a| !a.stored.read_only) {
                if store::add_drive(&qemu_img, dir, &a.stored)? {
                    h.added.push(a.stored.serial.clone());
                }
            }
        } else {
            let base = compat_record::base_of(&report.launch, build_id.as_deref())?;
            let new = store::Staging::new(req.repo, store::What::Layer, &instance_name)?;
            let qemu_img = store::qemu_img(&report.launch)?;
            let disks = store::create_overlays(&qemu_img, &report.launch, &new.dir)?;
            store::LayerFile {
                name: name.to_string(),
                instance: instance_name.clone(),
                state: store::LayerState::Ready,
                created_at: now(),
                origin: store::LayerOrigin::new_layer(),
                base,
                disks,
                network: Some(net.network.mode),
                ..Default::default()
            }
            .write(&new.dir)?;
            for a in drives.all.iter().filter(|a| !a.stored.read_only) {
                store::add_drive(&qemu_img, &new.dir, &a.stored)?;
            }
            let (dir, l) = new.publish(name)?;
            held = Some(Held {
                repo: req.repo,
                instance: &instance_name,
                dir,
                lock: Some(l),
                made: Some(Made::Layer(name.to_string())),
                added: (drives.all.iter().filter(|a| !a.stored.read_only))
                    .map(|a| a.stored.serial.clone())
                    .collect(),
            });
            layer_created = true;
        }
    }
    let disks_dir = match (&layer_dir, &from) {
        (Some(d), _) => Some(d.clone()),
        (None, Some(_)) => Some(paths.disks()),
        (None, None) => None,
    };
    if let Some(d) = &disks_dir {
        env.insert("LAYER_DIR".into(), d.display().to_string());
    }
    if let Some(f) = &from {
        env.insert("LOADVM".into(), f.file.tag.clone());
        env.insert("START_PAUSED".into(), "1".into());
    }
    // An isolated guest runs nothing before the supervisor has seen that the
    // QEMU which came up is isolated.
    // The same goes for one with drives, before the supervisor has seen that QEMU
    // opened the very files this start looked at and locked.
    if net.network.mode == Mode::Isolated || !drives.is_empty() {
        env.insert("START_PAUSED".into(), "1".into());
    }
    if !req.options.forwards.is_empty() {
        env.insert("HOSTFWD".into(), req.options.forwards.join(" "));
    }
    // Again with everything settled and the instance locked, so the record
    // says what the launcher will do and not what it would have done.
    let report = resolve(&req.options, &env, ports)?;
    vet(&instance_name, &report, &req.options)?;
    for f in &report.launch.forwards {
        if !free(&f.protocol, &f.host_address, f.host_port) {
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
        && !free("tcp", &vnc.address, p)
    {
        return Err(Error::conflict(
            "port_in_use",
            format!("QEMU VNC port {p} is taken; change VNC_DISPLAY"),
        ));
    }

    if let (Some(n), Some(f), Some((sources, facts))) = (&snapshot_name, &from, facts) {
        unsupported(&report.snapshot_support)?;
        let facts = if compat_record::sources(&report.launch)? == sources {
            facts
        } else {
            compat_record::facts(&report.launch)?
        };
        vet_snapshot(n, &f.file, &report, &facts)?;
        // Before the space is counted, which it takes some of.
        if let (Some(dir), Some(name)) = (&layer_dir, &req.options.layer)
            && fs::symlink_metadata(dir).is_ok()
        {
            replace_unfinished(req.repo, &instance_name, name, dir)?;
        }
        let target = match &layer_dir {
            Some(_) => store::root(req.repo, store::What::Layer),
            None => state.clone(),
        };
        private_dir(&target)?;
        let overlays: Vec<PathBuf> = f.file.disks.iter().map(|d| f.dir.join(&d.file)).collect();
        let plan = store::plan_copy(&overlays, &target, 0, store::reserved_bytes(&state, &target))?;
        plan.require(&target)?;
        space = Space {
            method: plan.method.to_string(),
            needed_bytes: plan.needed_bytes,
            available_bytes: plan.available_bytes,
        };
        if let Some(name) = &req.options.layer {
            let new = store::Staging::new(req.repo, store::What::Layer, &instance_name)?;
            store::LayerFile {
                name: name.clone(),
                instance: instance_name.clone(),
                state: store::LayerState::Restoring,
                created_at: now(),
                origin: store::LayerOrigin::of_snapshot(n, &f.file.origin.session),
                base: f.file.base.clone(),
                disks: f
                    .file
                    .disks
                    .iter()
                    .map(|d| store::StoredDisk {
                        // A layer's files grow; only a snapshot's have a length
                        // to hold them to.
                        file_bytes: None,
                        ..d.clone()
                    })
                    .collect(),
                drives: f.file.drives.iter().filter(|d| !d.read_only).cloned().collect(),
                network: Some(net.network.mode),
                ..Default::default()
            }
            .write(&new.dir)?;
            let (dir, l) = new.publish(name)?;
            held = Some(Held {
                repo: req.repo,
                instance: &instance_name,
                dir,
                lock: Some(l),
                made: Some(Made::Layer(name.clone())),
                added: Vec::new(),
            });
            layer_created = true;
        }
    }

    private_dir(&state)?;
    private_dir(&paths.dir)?;
    private_dir(paths.runtime.parent().unwrap_or(Path::new("/tmp")))?;
    private_dir(&paths.runtime)?;
    // What is made here goes again if this fails before a record says so.
    let mut made_dirs = MadeDirs {
        paths: &paths,
        id: &id,
        keep: false,
    };
    private_dir(&paths.tmp)?;
    if !net.network.host_services.is_empty() {
        hostservice::install(&req.program, &paths)?;
    }
    // Isolation goes in the layer before the session that has it exists, so
    // that nothing that fails from here on leaves a layer to be opened again
    // with a network. The default mode follows once a guest runs with it, by
    // `layer_mode_follows`.
    if let (Some(d), Mode::Isolated) = (&layer_dir, net.network.mode) {
        let mut l = store::LayerFile::read(d)?;
        if l.network != Some(Mode::Isolated) {
            l.network = Some(Mode::Isolated);
            l.write(d)?;
        }
    }
    if from.is_some() && layer_dir.is_none() {
        held = Some(Held {
            repo: req.repo,
            instance: &instance_name,
            lock: Some(store::make_locked_dir(&paths.disks())?),
            dir: paths.disks(),
            made: Some(Made::Copy),
            added: Vec::new(),
        });
    }

    let plan = &report.launch;
    let endpoint = |kind: &str| {
        plan.listeners.iter().find(|l| l.kind == kind).and_then(|l| {
            l.port
                .map(|p| format!("{}:{p}", if l.address.is_empty() { "0.0.0.0" } else { &l.address }))
        })
    };
    let now = now();
    let lease = req.options.lease.map(|secs| {
        let expires_unix = unix_now() + secs;
        Lease {
            seconds: secs,
            expires_at: rfc3339(Duration::from_secs(expires_unix)),
            expires_unix,
        }
    });
    let disk_mode = match (&layer_dir, &from) {
        (Some(_), _) => DiskMode::Layer,
        (None, Some(_)) => DiskMode::Copy,
        (None, None) if plan.snapshot => DiskMode::Ephemeral,
        (None, None) => DiskMode::Base,
    };
    let of_drives = plan.drives.iter().map(|d| DiskFile {
        role: drive::role_of(&d.serial),
        path: PathBuf::from(d.overlay.as_ref().unwrap_or(&d.path)),
        base: d.overlay.as_ref().map(|_| PathBuf::from(&d.path)),
        source: "drive".into(),
        read_only: d.read_only || plan.snapshot,
    });
    let disks = Disks {
        mode: disk_mode,
        layer: req.options.layer.clone(),
        layer_created,
        directory: disks_dir.clone(),
        files: plan
            .disks
            .iter()
            .map(|d| {
                let base = PathBuf::from(&d.path.value);
                let over = plan.overlays.iter().find(|o| o.role == d.role);
                DiskFile {
                    role: d.role.to_string(),
                    path: over.map_or_else(|| base.clone(), |o| PathBuf::from(&o.path)),
                    base: over.map(|_| base),
                    source: "instance".into(),
                    // -snapshot writes to temporary files of QEMU's own.
                    read_only: plan.snapshot,
                }
            })
            .chain(of_drives)
            .collect(),
        instance_lock: mode,
    };
    let restore = from.as_ref().zip(snapshot_name.as_ref()).map(|(f, n)| Restore {
        snapshot: n.clone(),
        created_at: f.file.created_at.clone(),
        origin_session: f.file.origin.session.clone(),
        origin_channel: f.file.channel.clone(),
        layer: req.options.layer.clone(),
        phase: "copying".into(),
        space,
        baseline: f.file.baseline.clone(),
        baseline_problem: f.file.baseline_problem.clone(),
        prompt_seen: f.file.console.prompt_seen,
        nic: f.file.nic.clone(),
        network_changed: net.changed_from,
        ..Default::default()
    });
    for (s, up) in net.network.host_services.iter_mut().zip(&listening) {
        s.listening_at_start = Some(*up);
    }
    let mut record = Record {
        record_version: RECORD_VERSION,
        id: id.clone(),
        instance: instance_name.clone(),
        instance_dir: report.directory.clone(),
        repo_root: req.repo.root.clone(),
        state: SessionState::Starting,
        created_at: now.clone(),
        started_at: Some(now.clone()),
        updated_at: now,
        host: json!({ "hostname": hostname(), "os": req.host.os(), "machine": req.host.machine() }),
        options: req.options.clone(),
        session_env: env.clone(),
        summary: json!({
            "kind": if restore.is_some() { Kind::Restore } else { Kind::Boot },
            "device": plan.device.value,
            "arch": plan.arch.value,
            "product": report.product.code.clone().or(report.product.builder_default.clone()),
            "product_source": report.product.source,
            // What the instance was built with, which the launch profile
            // cannot change.
            "build_profile": report.build.plan["profile"]["value"],
            "montero": report.build.plan["montero"]["effective"],
            "build_id": report.build.build_info["build_id"],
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
            "allocated": allocated,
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
        reservation: None,
        lease,
        access: None,
        boots: Vec::new(),
        engines: Vec::new(),
        applications: Vec::new(),
        resets: 0,
        reset_log: 0,
        guest_shutdown: None,
        identity: json!({
            "runtime": crate::identity::runtime_build(),
            "launch_profile": req.options.profile.clone().unwrap_or_else(|| "default".into()),
            "montero_session": channel,
            // The whole manifest, so a later rebuild of the instance cannot
            // change which build this session is reported as.
            "instance_build": report.build.build_info,
            "last_check": null,
        }),
        kind: if restore.is_some() { Kind::Restore } else { Kind::Boot },
        disks: Some(disks),
        channel: channel.clone(),
        operation: None,
        interrupted: None,
        snapshots: Vec::new(),
        snapshot_support: json!(report.snapshot_support),
        restore,
        network: net.network.clone(),
        input: None,
        input_release: true,
        drives: drives.report(disk_mode, held.as_ref().map_or(&[], |h| &h.added)),
        drive_warnings: Vec::new(),
        journal_cut: None,
        serial_cut: None,
        extra: std::env::var(START_REQUEST)
            .map(|id| ("start_request".to_string(), Value::String(id)))
            .into_iter()
            .collect(),
    };
    if !drives.is_empty() && !drives_offered(&report) {
        record.drive_warnings.push(json!({
            "code": "drive_not_offered",
            "message": format!(
                "{instance_name} was built before QEngine let its application see such drives: the disk is there and nothing offers it; build it again with --force"
            ),
        }));
    }
    let unplugged: Vec<PathBuf> = (layer_dir.iter())
        .filter_map(|d| store::LayerFile::read(d).ok())
        .flat_map(|l| l.drives)
        .filter(|d| !record.drives.iter().any(|r| r.serial == d.serial))
        .map(|d| d.path)
        .collect();
    if !unplugged.is_empty() {
        record.drive_warnings.push(json!({
            "code": "layer_drives_unplugged",
            "message": format!(
                "layer {} also holds changes to {}, which this start does not attach",
                req.options.layer.as_deref().unwrap_or_default(),
                unplugged.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
            ),
            "paths": unplugged,
        }));
    }
    record.event(format!(
        "created; lock {} {}",
        lock.path.display(),
        if mode == LockMode::Shared {
            "shared"
        } else {
            "exclusive"
        }
    ));
    if let Some(v) = &record.restore {
        let what = format!("restoring snapshot {} of session {}", v.snapshot, v.origin_session);
        record.event(what);
    }
    if let Some(l) = &record.lease {
        record.event(format!("lease {} s, until {}", l.seconds, l.expires_at));
    }
    match (net.changed_from, net.network.inherited) {
        (Some(was), _) => record.event(format!(
            "network {}, asked for in place of {}",
            net.network.mode.name(),
            was.name()
        )),
        (None, true) => record.event("network isolated, as it was before"),
        (None, false) => {}
    }
    if reserved.is_some() {
        // Take the reservation up under its record lock: a stop that got there
        // first wins, and this start is refused with the instance released.
        let mut refused = None;
        let mut expired = false;
        let taken = update(&paths, |r| {
            if r.state != SessionState::Reserved || r.stop_requested_at.is_some() {
                refused = Some(effective_state(r));
                return;
            }
            // It may have expired while the launch was being checked.
            if r.reservation.as_ref().is_some_and(|v| v.expires_unix <= unix_now()) {
                expired = true;
                refused = Some(SessionState::Reserved);
                return;
            }
            let mut events = std::mem::take(&mut r.events);
            events.append(&mut record.events);
            record.events = events;
            record.created_at = r.created_at.clone();
            record.reservation = r.reservation.clone();
            *r = record.clone();
        });
        if let Err(e) = taken {
            // Swept between the check and now: take back the directories this
            // start made for a record that is gone.
            if !paths.record.exists() {
                remove_runtime(&paths, &id);
                let _ = fs::remove_dir_all(&paths.dir);
            }
            return Err(e);
        }
        if let Some(st) = refused {
            remove_runtime(&paths, &id);
            let _ = fs::remove_dir_all(&paths.tmp);
            return Err(if expired {
                Error::conflict("reservation_expired", format!("reservation {id} expired unused"))
            } else {
                Error::conflict(
                    "session_stopped",
                    format!("session {id} was stopped before it started ({st:?})"),
                )
            }
            .with_details(json!({ "session": id })));
        }
    } else {
        write_atomic(
            &paths.record,
            &serde_json::to_vec_pretty(&record).expect("records serialize"),
        )?;
    }
    // From here the record says which ports and space this session has, and its
    // supervisor owns the disks.
    made_dirs.keep = true;
    if let Some(h) = &mut held {
        h.made = None;
        h.added.clear();
    }
    if let Some(d) = &layer_dir {
        let _ = store::LayerFile::read(d).and_then(|mut l| {
            l.last_session = Some(id.clone());
            l.last_started_at = record.started_at.clone();
            l.write(d)
        });
    }
    drop(starting);

    // Kept here until the supervisor has its copies: were they let go first,
    // somebody else's layer could have the name by the time a failed spawn is
    // cleared up after.
    let disk_lock = held.as_mut().and_then(|h| h.lock.take());
    let mut fds = vec![("QENGINE_LOCK_FD", lock.fd())];
    if let Some(l) = &disk_lock {
        fds.push(("QENGINE_LAYER_LOCK_FD", l.fd()));
    }
    if let Some(f) = &from {
        fds.push(("QENGINE_SNAPSHOT_LOCK_FD", f.lock.fd()));
    }
    let drive_fds: Vec<RawFd> = drives.all.iter().map(|a| a.image.fd()).collect();
    let mut cmd = Command::new(&req.program);
    if !drive_fds.is_empty() {
        let list: Vec<String> = drive_fds.iter().map(|fd| fd.to_string()).collect();
        cmd.env("QENGINE_DRIVE_FDS", list.join(","));
    }
    cmd.arg("--root")
        .arg(&req.repo.root)
        .arg("__supervise")
        .arg(&id)
        .envs(&env)
        .envs(fds.iter().map(|(k, fd)| (k, fd.to_string())))
        .env("QENGINE_STATE_DIR", &state)
        .env("TMPDIR", &paths.tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(b) = &req.options.audio_backend {
        cmd.env("AUDIODEV_BACKEND", b);
    }
    let passed: Vec<RawFd> = fds.iter().map(|(_, fd)| *fd).chain(drive_fds).collect();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Keep the locks across exec, into the supervisor.
            for fd in &passed {
                if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            take_back_drives(&record, disk_lock.as_ref());
            abandon_disks(req.repo, &record, disk_lock);
            let _ = fs::remove_dir_all(&paths.runtime);
            let _ = fs::remove_dir_all(&paths.tmp);
            update(&paths, |r| {
                r.state = SessionState::Failed;
                r.failure = Some(Failure {
                    code: "supervisor_spawn_failed".into(),
                    message: e.to_string(),
                });
            })?;
            return Err(
                Error::internal("supervisor_spawn_failed", e.to_string()).with_details(json!({ "session": id }))
            );
        }
    };
    // The supervisor holds its own copies now.
    drop((lock, disk_lock, from, drives));

    let deadline = Instant::now()
        + req.wait.unwrap_or_else(|| {
            let copy = record.restore.as_ref().map_or(0, |v| v.space.needed_bytes);
            default_wait(&record.options, copy)
        });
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
                    Err(start_failure(&r))
                }
            };
        }
        if let Ok(Some(status)) = child.try_wait() {
            // The supervisor exited. If it left the record starting it died
            // before writing an outcome; either way the branch above reports
            // whatever the record now says.
            let mut died = false;
            let r = update(&paths, |r| {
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
                    died = true;
                }
            })?;
            if died && r.qemu.is_none() {
                // Its locks went with it. One a QEMU it did not record still has
                // is not to be had, and the disks stay.
                let dir = r.disks.as_ref().and_then(|d| d.directory.as_ref());
                if let Some(lock) = dir.and_then(|d| store::lock_dir(d, true).ok()) {
                    take_back_drives(&r, Some(&lock));
                    abandon_disks(req.repo, &r, Some(lock));
                }
            }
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

/// What a start says of a session that ended before it ran.
pub fn start_failure(r: &Record) -> Error {
    let (code, message) = match &r.failure {
        Some(f) => (f.code.clone(), f.message.clone()),
        None => (
            "start_failed".to_string(),
            "the session ended while starting".to_string(),
        ),
    };
    // A restore that was stopped did not fail.
    let status = match code.as_str() {
        "cancelled" | "lease_expired" if r.kind == Kind::Restore => Status::Cancelled,
        _ => Status::GuestFailure,
    };
    Error::new(status, &code, message).with_details(json!({ "session": r.id, "reason": last_reason(r), "record": r }))
}

/// The supervisor is this process's child until the caller exits; reap it if
/// it has already finished so it does not linger as a zombie meanwhile.
fn reap(child: &mut Child) {
    let _ = child.try_wait();
}

pub(crate) fn log(paths: &Paths, msg: &str) {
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

/// From the options and the plan alike: neither alone is to lose it.
fn is_isolated(r: &Record) -> bool {
    r.network.mode == Mode::Isolated || r.launch["network"]["mode"] == Mode::Isolated.name()
}

/// For an isolated session, whether the QEMU that runs has the network that was
/// planned and no other, and for one with host services, whether it has those.
/// `peer` is the process that serves its QMP.
fn isolation(r: &Record, pid: i32, peer: Option<i32>) -> std::result::Result<(), String> {
    let isolated = is_isolated(r);
    if !isolated && r.network.host_services.is_empty() {
        return Ok(());
    }
    // A wrapper that starts QEMU rather than become it shows the planned
    // arguments as its own.
    match peer {
        Some(p) if p == pid => {}
        Some(p) => {
            return Err(format!(
                "process {p} serves QMP and not the launcher's own {pid}, so its network is not known; a wrapper has to exec QEMU"
            ));
        }
        None => return Err("which process serves QMP cannot be told, so its network is not known".into()),
    }
    let argv: Vec<String> = serde_json::from_value(r.launch["qemu_argv"].clone()).unwrap_or_default();
    let live = process::argv(pid).ok_or("QEMU's command line cannot be read, so its network is not known")?;
    match isolated {
        true => network::confirm(&argv, &live),
        false => network::confirm_services(&argv, &live),
    }
}

/// A QEMU that answers, over the connection it did so on: its peer is who is
/// asked about below, and nobody else gets in between.
struct Up {
    qmp: Qmp,
    status: String,
    accel: Option<String>,
    version: Option<String>,
}

fn qmp_up(paths: &Paths, pid: i32) -> Option<Up> {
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
    Some(Up {
        qmp: q,
        status: status
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        accel,
        version,
    })
}

/// Quit QEMU for an expired lease: power-off first, though Engine OS ignores
/// it, then QMP quit, then SIGKILL, a few seconds each.
fn end_qemu(child: &mut Child, events: Option<&mut Qmp>, paths: &Paths) {
    let gone = |child: &mut Child, secs: u64| {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if child.try_wait().ok().flatten().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    let mut own = match events {
        Some(_) => None,
        None => Qmp::connect(&paths.qmp, Duration::from_secs(2)).ok(),
    };
    let q = events.or(own.as_mut());
    if let Some(q) = q {
        let _ = q.execute("system_powerdown", None);
        if gone(child, 5) {
            return;
        }
        let _ = q.execute("quit", None);
        if gone(child, 5) {
            return;
        }
    }
    let _ = child.kill();
}

/// Keep a QMP event: every one goes to the events log with the host's time;
/// shutdowns and resets also go in the record.
fn on_qmp_event(paths: &Paths, ev: &Value) {
    let line =
        json!({ "host_time": now(), "event": ev["event"], "data": ev.get("data"), "timestamp": ev.get("timestamp") });
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.events_log)
    {
        let _ = writeln!(f, "{line}");
    }
    let reason = ev["data"]["reason"].as_str().unwrap_or("unknown").to_string();
    match ev["event"].as_str() {
        Some("SHUTDOWN") => {
            let _ = update(paths, |r| {
                r.guest_shutdown = Some(json!({ "at": now(), "data": ev.get("data") }));
                r.event(format!("QMP SHUTDOWN ({reason})"));
            });
        }
        Some("RESET") => {
            let log = fs::metadata(&paths.serial_log).map_or(0, |m| m.len());
            let _ = update(paths, |r| {
                r.resets += 1;
                r.reset_log = log;
                r.event(format!("QMP RESET ({reason})"));
            });
        }
        // Input whose time stood still while the guest did gets it back.
        Some("RESUME") => crate::input::on_resume(paths),
        Some(e @ ("POWERDOWN" | "GUEST_PANICKED" | "GUEST_CRASHLOADED")) => {
            let e = e.to_string();
            let _ = update(paths, |r| r.event(format!("QMP {e}")));
        }
        _ => {}
    }
}

/// serial.log may take this much. Legacy units write Engine's output to the
/// console, and a guest that does so for days would fill the host's disk.
const SERIAL_CAP: u64 = 256 << 20;

/// SERIAL_CAP, or the few bytes a test makes it.
fn serial_cap() -> u64 {
    std::env::var("QENGINE_TEST_SERIAL_CAP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SERIAL_CAP)
}

/// Take the middle out of a console log at its limit, leaving an eighth of the
/// limit from its beginning, where the boot is, and as much from its end. QEMU
/// cannot be told to stop, since it swaps no chardev the PL011 uses, so the file
/// is cut while QEMU appends to it, and what it writes in that instant can be
/// lost. The bytes taken out, and where `mark` in the old file is in the new.
fn cut_serial_log(path: &Path, cap: u64, mark: u64) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::FileExt;
    let f = OpenOptions::new().read(true).append(true).open(path)?;
    let (len, keep) = (f.metadata()?.len(), cap / 8);
    let mut tail = vec![0u8; keep as usize];
    f.read_exact_at(&mut tail, len - keep)?;
    // From the start of a line, if there is one.
    let skip = tail.iter().position(|&b| b == b'\n').map_or(0, |n| n + 1);
    let tail = &tail[skip..];
    let out = len - keep - tail.len() as u64;
    let said = format!("\n[qengine: {out} bytes of this log were dropped here]\n");
    f.set_len(keep)?;
    (&f).write_all(&[said.as_bytes(), tail].concat())?;
    let from = keep + said.len() as u64;
    let mark = if mark <= keep {
        mark
    } else {
        from + mark.saturating_sub(len - tail.len() as u64)
    };
    Ok((out, mark))
}

/// Puts what a session logs on the disk every few seconds. A Pi that lost its
/// power 10 s into a session came back with serial.log, journal-stream.jsonl
/// and qmp-events.jsonl all empty, 22 s old lines included: a filesystem may
/// hold what was only written for half a minute, and QEMU never flushes these.
/// The guest's own disks need none of this, since QEMU passes each flush on.
#[derive(Default)]
struct LogSync {
    /// The inode, size and time of change of each file as last flushed.
    done: BTreeMap<PathBuf, (u64, u64, i64, i64)>,
}

impl LogSync {
    const EVERY: Duration = Duration::from_secs(5);

    /// In a thread of its own, for as long as the process lives: a flush waits
    /// for the disk, on an SD card for seconds, and the supervisor's loop has a
    /// lease to keep.
    fn follow(paths: &Paths) {
        let paths = paths.clone();
        std::thread::spawn(move || {
            let mut s = LogSync::default();
            loop {
                std::thread::sleep(Self::EVERY);
                s.round(&paths);
            }
        });
    }

    /// Flush the logs that changed since the last round, and say how many did.
    fn round(&mut self, p: &Paths) -> usize {
        let mut flushed = 0;
        let mut new_file = false;
        for path in [
            &p.serial_log,
            &p.diag_log,
            &p.events_log,
            &p.launcher_log,
            &p.supervisor_log,
        ] {
            let Ok(f) = File::open(path) else { continue };
            let Ok(m) = f.metadata() else { continue };
            let seen = (m.ino(), m.len(), m.mtime(), m.mtime_nsec());
            let before = self.done.get(path);
            if before == Some(&seen) {
                continue;
            }
            // Plain fsync, as for a snapshot's copy: std's also empties the
            // drive's own cache on macOS, too much for every few seconds.
            // SAFETY: fsync on a descriptor `f` owns.
            if unsafe { libc::fsync(f.as_raw_fd()) } != 0 {
                continue;
            }
            new_file |= before.is_none_or(|b| b.0 != seen.0);
            self.done.insert(path.clone(), seen);
            flushed += 1;
        }
        if new_file && let Ok(d) = File::open(&p.dir) {
            let _ = d.sync_all();
        }
        flushed
    }
}

/// The guest journal, followed over SSH into the session directory so it
/// outlives snapshot disks and the VM. Restarted after a reboot or a dropped
/// connection, from the last cursor when the boot is the same one.
struct Follower {
    cap: u64,
    child: Option<Child>,
    /// The boot access was recorded for when the child was started.
    boot: Option<String>,
    reader: Option<std::thread::JoinHandle<()>>,
    /// The boot (as journald writes it, without dashes) and cursor last seen.
    last: std::sync::Arc<std::sync::Mutex<(String, String)>>,
    written: std::sync::Arc<std::sync::atomic::AtomicU64>,
    next_try: Instant,
}

/// Engine logs at debug level; past this the stream stops growing.
const JOURNAL_CAP: u64 = 512 << 20;

/// JOURNAL_CAP, or the few bytes a test makes it.
fn journal_cap() -> u64 {
    std::env::var("QENGINE_TEST_JOURNAL_CAP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(JOURNAL_CAP)
}

/// Holds the stream QEMU writes from the diagnostics port to the same cap. QEMU
/// has no limit for a file chardev, so at the cap the port's end is made the
/// null one, which keeps taking what the guest sends. That lasts as long as the
/// QEMU does: neither a guest reset nor `access prepare` emptying the file
/// opens it again. A journal followed over SSH ends at the cap by itself, and
/// is recorded here all the same, since it goes into the same file.
struct StreamCap {
    cap: u64,
    next: Instant,
    /// Set from the first look that found the cap reached. A request that timed
    /// out may have been carried out, so nothing after this is certain.
    cut: Option<JournalCut>,
    ended: bool,
    recorded: bool,
    said: bool,
}

impl StreamCap {
    fn new() -> StreamCap {
        StreamCap {
            cap: journal_cap(),
            next: Instant::now(),
            cut: None,
            ended: false,
            recorded: false,
            said: false,
        }
    }

    /// Called every round of the supervisor's loop with its own connection to
    /// the events monitor, since a client can hold the other for long. Returns
    /// the cut once it is made, until it is recorded: the disk may be full.
    fn tick(&mut self, paths: &Paths, events: Option<&mut Qmp>) -> Option<JournalCut> {
        if self.recorded || Instant::now() < self.next {
            return None;
        }
        self.next = Instant::now() + Duration::from_secs(1);
        if self.cut.is_none() {
            let bytes = fs::metadata(&paths.diag_log).map_or(0, |m| m.len());
            if bytes < self.cap {
                return None;
            }
            self.cut = Some(JournalCut { at: now(), bytes });
        }
        if !self.ended {
            let null = json!({ "id": "diag", "backend": { "type": "null", "data": {} } });
            if let Err(e) = events?.execute("chardev-change", Some(null)) {
                if !self.said {
                    log(paths, &format!("ending the journal stream: {}", e.message));
                    self.said = true;
                }
                self.next = Instant::now() + Duration::from_secs(3);
                return None;
            }
            self.ended = true;
        }
        self.cut.clone()
    }
}

impl Follower {
    fn new() -> Follower {
        Follower {
            cap: journal_cap(),
            child: None,
            boot: None,
            reader: None,
            last: Default::default(),
            written: Default::default(),
            next_try: Instant::now(),
        }
    }

    fn tick(&mut self, paths: &Paths, r: &Record) {
        use std::sync::atomic::Ordering;
        // Only the boot access was recorded for: one after it has its journal
        // from the port or from here once `access prepare` has settled which,
        // and the file takes one writer.
        let boot = r
            .access
            .as_ref()
            .filter(|a| a.journal == "ssh")
            .and_then(|a| a.boot_id.clone());
        if let Some(c) = &mut self.child {
            if matches!(c.try_wait(), Ok(None)) {
                if boot.is_some() && boot == self.boot {
                    return;
                }
                let _ = c.kill();
                let _ = c.wait();
            }
            self.child = None;
            if let Some(t) = self.reader.take() {
                let _ = t.join();
            }
            self.next_try = Instant::now() + Duration::from_secs(3);
        }
        if Instant::now() < self.next_try || self.written.load(Ordering::Relaxed) >= self.cap {
            return;
        }
        self.next_try = Instant::now() + Duration::from_secs(3);
        let Some(asked) = boot else {
            return;
        };
        let Ok(target) = crate::guest::SshTarget::from_record(r) else {
            return;
        };
        let (mut boot, mut cursor) = self.last.lock().map(|g| g.clone()).unwrap_or_default();
        // A restored guest's journal begins with the origin's, which is not
        // this session's to report.
        if cursor.is_empty()
            && let Some(c) = crate::guest::journal_from(r)
            && let Some(b) = r.access.as_ref().and_then(|a| a.boot_id.as_ref())
        {
            (boot, cursor) = (b.replace('-', ""), c);
        }
        let id = asked.replace('-', "");
        let from = if boot == id && !cursor.is_empty() {
            format!("--after-cursor={}", crate::guest::shell_quote(&cursor))
        } else {
            "-n all".into()
        };
        let remote = format!(
            "b=$(tr -d - < /proc/sys/kernel/random/boot_id); [ \"$b\" = {} ] || exit 0; exec journalctl -b 0 -o json --no-pager -f {from}",
            crate::guest::shell_quote(&id)
        );
        let mut cmd = target.command(10, &remote);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else { return };
        let out = child.stdout.take().expect("piped");
        // The same file the diagnostics port writes, so the copy back at exit
        // keeps it. `ssh` is recorded only once nothing writes to the port.
        let (last, written, file) = (self.last.clone(), self.written.clone(), paths.diag_log.clone());
        let cap = self.cap;
        self.reader = Some(std::thread::spawn(move || {
            use std::io::BufRead;
            let Ok(mut f) = OpenOptions::new().create(true).append(true).mode(0o600).open(&file) else {
                return;
            };
            let mut r = std::io::BufReader::new(out);
            let mut line = Vec::new();
            // A line may be as long as the guest likes. One past this is dropped
            // rather than kept in memory.
            const LONGEST: u64 = 16 << 20;
            let mut inside = false;
            while std::io::Read::take(&mut r, LONGEST)
                .read_until(b'\n', &mut line)
                .unwrap_or(0)
                > 0
            {
                if written.load(Ordering::Relaxed) >= cap {
                    break;
                }
                let rest_of_one = std::mem::replace(&mut inside, !line.ends_with(b"\n"));
                if !rest_of_one && !inside && f.write_all(&line).is_ok() {
                    written.fetch_add(line.len() as u64, Ordering::Relaxed);
                    if let Ok(v) = serde_json::from_slice::<Value>(&line)
                        && let (Some(b), Some(c)) = (v["_BOOT_ID"].as_str(), v["__CURSOR"].as_str())
                        && let Ok(mut g) = last.lock()
                    {
                        *g = (b.to_string(), c.to_string());
                    }
                }
                line.clear();
            }
        }));
        self.child = Some(child);
        self.boot = Some(asked);
    }

    fn stop(&mut self) {
        if let Some(c) = &mut self.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

/// A descriptor `start` handed down, closed on exec from here on: everything
/// this process starts would otherwise keep the lock for as long as it runs. The
/// launcher is given it back by itself.
fn handed(var: &str) -> Option<RawFd> {
    adopt_fd(std::env::var(var).ok()?.parse().ok()?)
}

fn adopt_fd(fd: RawFd) -> Option<RawFd> {
    // SAFETY: fcntl on a number from the environment; a bad one fails.
    (fd > 2 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0).then_some(fd)
}

/// Whether a descriptor holds the instance's lock in the mode given. Asking for
/// another mode than it has would change it: LOCK_EX tries to upgrade a shared
/// lock and drops it, and LOCK_SH quietly downgrades an exclusive one.
fn holds_instance(fd: RawFd, path: &Path, mode: LockMode) -> bool {
    let op = match mode {
        LockMode::Exclusive => libc::LOCK_EX,
        LockMode::Shared => libc::LOCK_SH,
    };
    // SAFETY: fstat and flock on an open descriptor.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(fd, &mut st) == 0
            && fs::metadata(path).is_ok_and(|m| m.dev() == st.st_dev as u64 && m.ino() == st.st_ino as u64)
            && libc::flock(fd, op | libc::LOCK_NB) == 0
    }
}

/// The drives' descriptors as start handed them over, each the image its record
/// names and locked as the session needs it. None when one is not.
fn drive_locks(r: &Record) -> Option<Vec<RawFd>> {
    let list = std::env::var("QENGINE_DRIVE_FDS").unwrap_or_default();
    let fds: Vec<RawFd> = list
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().ok().and_then(adopt_fd))
        .collect::<Option<_>>()?;
    let held = |(fd, d): (&RawFd, &SessionDrive)| {
        let op = if d.writes == Writes::File {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        // SAFETY: fstat and flock on an open descriptor.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            libc::fstat(*fd, &mut st) == 0
                && (st.st_dev as u64, st.st_ino as u64) == (d.device, d.inode)
                && libc::flock(*fd, op | libc::LOCK_NB) == 0
        }
    };
    (fds.len() == r.drives.len() && fds.iter().zip(&r.drives).all(held)).then_some(fds)
}

/// How one QEMU ended, for the supervisor to go on from.
struct VmEnd {
    status: std::process::ExitStatus,
    /// The session got to running.
    running: bool,
    /// Why the restore attempt it was for failed.
    failed: Option<Reason>,
}

impl VmEnd {
    /// An attempt that never started QEMU, as the end of one.
    fn without(why: Reason) -> VmEnd {
        use std::os::unix::process::ExitStatusExt;
        VmEnd {
            status: std::process::ExitStatus::from_raw(1 << 8),
            running: false,
            failed: Some(why),
        }
    }
}

struct Supervisor<'a> {
    repo: &'a Repo,
    id: &'a str,
    paths: Paths,
    /// The record as last read.
    current: Record,
    /// The instance's lock, which QEMU inherits.
    instance_lock: RawFd,
    /// The layer's or the copy's, which it inherits too.
    disk_lock: Option<store::EntryLock>,
    /// The images of its drives, in the record's order, which it inherits too.
    drive_locks: Vec<RawFd>,
    /// Whether a guest with drives may have run, which starts paused.
    guest_ran: bool,
    /// The snapshot's, shared, until nothing will copy it again.
    snapshot_lock: Option<store::EntryLock>,
    /// When the lease ends, by the boot clock.
    lease_at: Option<Duration>,
    lease_fired: bool,
}

/// The time since the host booted. Unlike the wall clock it does not jump when
/// NTP first answers, which on a Pi without an RTC battery can be long after
/// the start, and on Linux it counts a suspend, which Instant leaves out.
fn boot_clock() -> Duration {
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(not(target_os = "linux"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    // SAFETY: a zeroed timespec is a valid one for the call to fill in, and
    // both clocks always exist.
    let t = unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(CLOCK, &mut t);
        t
    };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// The lease's end by the boot clock, given what both clocks say now. Never
/// further off than the lease is long, should the wall clock have been set back
/// since `start` read it.
fn lease_end(l: &Lease, wall: Duration, boot: Duration) -> Duration {
    let left = Duration::from_secs(l.expires_unix).saturating_sub(wall);
    boot + left.min(Duration::from_secs(l.seconds))
}

fn lease_over(at: Option<Duration>) -> bool {
    at.is_some_and(|at| boot_clock() >= at)
}

fn reason_of(code: &str, e: &Error) -> Reason {
    Reason {
        code: code.into(),
        message: e.message.clone(),
        problems: Vec::new(),
    }
}

/// The detached half of `start`: runs the launcher, records what started and
/// how it ended, then releases the instance by exiting. A restore may run it
/// more than once, each time over a new copy of the snapshot.
pub fn supervise(repo: &Repo, id: &str) -> Result<()> {
    check_id(id)?;
    let state = state_root(repo);
    let record = read_record(&state.join(id))?;
    let paths = record.paths.clone();
    // Launch only under the locks start took: each inherited descriptor must be
    // the file at its path and hold it. QENGINE_SESSION in the environment
    // alone is not that proof.
    let disks = record.disks.clone().unwrap_or_default();
    let mut lock_ok = true;
    let instance_lock = handed("QENGINE_LOCK_FD")
        .filter(|fd| holds_instance(*fd, &record.instance_dir.join(".run.lock"), disks.instance_lock));
    let mut adopt = |var: &str, dir: &Path, exclusive: bool| {
        // SAFETY: start passed the descriptor for this process alone.
        let lock = handed(var).and_then(|fd| unsafe { store::EntryLock::adopt(fd, exclusive, dir) }.ok());
        lock_ok &= lock.is_some();
        lock
    };
    let disk_lock = disks
        .directory
        .as_ref()
        .and_then(|d| adopt("QENGINE_LAYER_LOCK_FD", d, true));
    let snapshot = match &record.restore {
        Some(v) => Some(store::entry_dir(
            repo,
            store::What::Snapshot,
            &record.instance,
            &v.snapshot,
        )?),
        None => None,
    };
    let snapshot_lock = snapshot
        .as_ref()
        .and_then(|d| adopt("QENGINE_SNAPSHOT_LOCK_FD", d, false));
    log(
        &paths,
        &format!(
            "supervisor {} for {} holding lock fd {instance_lock:?}, disks {:?}, snapshot {:?}",
            std::process::id(),
            record.instance,
            disk_lock.as_ref().map(|l| l.fd()),
            snapshot_lock.as_ref().map(|l| l.fd())
        ),
    );
    let drive_locks = drive_locks(&record);
    lock_ok &= drive_locks.is_some();
    let me = process::identify(std::process::id() as i32);
    let r = update(&paths, |r| {
        r.supervisor = me.clone();
        r.event("supervisor started");
    })?;
    let Some(instance_lock) =
        instance_lock.filter(|_| lock_ok && r.state == SessionState::Starting && r.qemu.is_none())
    else {
        // A stop that came before this process was on record has ended the
        // session, and left the disks to whoever holds them.
        if r.qemu.is_none() && disk_lock.is_some() {
            take_back_drives(&r, disk_lock.as_ref());
            abandon_disks(repo, &r, disk_lock);
        }
        update(&paths, |r| {
            if r.state.terminal() {
                return;
            }
            r.state = SessionState::Failed;
            r.failure = Some(Failure {
                code: "lock_not_held".into(),
                message: "the supervisor was not handed the locks of a starting session".into(),
            });
        })?;
        return Ok(());
    };
    let mut sup = Supervisor {
        repo,
        id,
        paths: paths.clone(),
        // Once, so nothing later moves it: not the clock, nor the record.
        lease_at: record.lease.as_ref().map(|l| {
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            lease_end(l, wall, boot_clock())
        }),
        lease_fired: false,
        current: r,
        instance_lock,
        disk_lock,
        drive_locks: drive_locks.unwrap_or_default(),
        guest_ran: false,
        snapshot_lock,
    };
    if sup.current.stop_requested_at.is_some() {
        take_back_drives(&sup.current, sup.disk_lock.as_ref());
        abandon_disks(repo, &sup.current, sup.disk_lock.take());
        update(&paths, |r| {
            r.state = SessionState::Failed;
            r.failure = Some(Failure {
                code: "cancelled".into(),
                message: "stopped before QEMU was started".into(),
            });
            r.event("cancelled before launch");
        })?;
        remove_runtime(&paths, id);
        let _ = fs::remove_dir_all(&paths.tmp);
        return Ok(());
    }
    LogSync::follow(&paths);
    let end = match &snapshot {
        Some(dir) => sup.restore(dir),
        None => sup.run_vm(None).map(Some),
    };
    let end = match end {
        Ok(end) => end,
        Err(e) => {
            // Nothing runs any more; say so and let the instance go.
            log(&paths, &format!("giving up: {}", e.message));
            if !sup.guest_ran {
                take_back_drives(&sup.current, sup.disk_lock.as_ref());
            }
            abandon_disks(repo, &sup.current, sup.disk_lock.take());
            sup.update(|r| {
                if !r.state.terminal() {
                    r.state = SessionState::Failed;
                    r.failure.get_or_insert(Failure {
                        code: e.code.clone(),
                        message: e.message.clone(),
                    });
                }
            })?;
            remove_runtime(&paths, id);
            let _ = fs::remove_dir_all(&paths.tmp);
            return Ok(());
        }
    };
    sup.finish(end)
}

impl Supervisor<'_> {
    /// Take the record as it is now, but for what an older qengine dropped from
    /// it, which update() puts back.
    fn reread(&mut self) -> Result<()> {
        let mut r = read_record(&self.paths.dir)?;
        let was = &mut self.current;
        if r.restore.is_none() && was.restore.is_some() {
            r.restore = was.restore.take();
            r.kind = was.kind;
        }
        r.disks = r.disks.or(was.disks.take());
        if r.channel.is_empty() {
            r.channel = std::mem::take(&mut was.channel);
        }
        self.current = r;
        Ok(())
    }

    /// update(), putting back what an older qengine would have dropped from a
    /// record it rewrote without knowing the fields.
    fn update(&mut self, f: impl FnOnce(&mut Record)) -> Result<Record> {
        let (kind, disks, channel, restore) = (
            self.current.kind,
            self.current.disks.clone(),
            self.current.channel.clone(),
            self.current.restore.clone(),
        );
        let r = update(&self.paths, |r| {
            if r.restore.is_none() && restore.is_some() {
                r.restore = restore;
                r.kind = kind;
            }
            if r.disks.is_none() {
                r.disks = disks;
            }
            if r.channel.is_empty() {
                r.channel = channel;
            }
            f(r);
        })?;
        self.current = r.clone();
        Ok(r)
    }

    /// Change the attempt under way.
    fn attempt(&mut self, f: impl FnOnce(&mut Restore, &mut crate::restore::Attempt)) {
        let _ = self.update(|r| {
            if let Some(v) = &mut r.restore
                && let Some(mut a) = v.attempts.pop()
            {
                f(v, &mut a);
                v.attempts.push(a);
            }
        });
    }

    /// Why to give up now: a stop, or the lease.
    fn ended(&mut self) -> Option<Reason> {
        let _ = self.reread();
        // The supervisor asks QEMU to stop for this too, which is no stop of
        // the caller's.
        if let Some(f) = self
            .current
            .failure
            .as_ref()
            .filter(|f| f.code == reason::ACCEL_UNAVAILABLE)
        {
            return Some(Reason {
                code: f.code.clone(),
                message: f.message.clone(),
                problems: Vec::new(),
            });
        }
        if lease_over(self.lease_at) {
            let secs = self.current.lease.as_ref().map_or(0, |l| l.seconds);
            return Some(Reason {
                code: reason::LEASE_EXPIRED.into(),
                message: format!("the {secs} s lease ran out during the restore"),
                problems: Vec::new(),
            });
        }
        self.current.stop_requested_at.is_some().then(|| Reason {
            code: reason::CANCELLED.into(),
            message: "stopped during the restore".into(),
            problems: Vec::new(),
        })
    }

    /// Run the snapshot until the guest is up, once or as often as the caller
    /// allows, and record every attempt. None when none got that far.
    fn restore(&mut self, snapshot: &Path) -> Result<Option<VmEnd>> {
        let target = self
            .current
            .disks
            .as_ref()
            .and_then(|d| d.directory.clone())
            .ok_or_else(|| Error::internal("no_disks", "a restore without a directory for its disks"))?;
        let files: Vec<PathBuf> = store::SnapshotFile::read(snapshot)?
            .disks
            .iter()
            .map(|d| snapshot.join(&d.file))
            .collect();
        let attempts = self.current.options.attempts.unwrap_or(1).max(1);
        for number in 1..=attempts {
            let last = number == attempts;
            let started = now();
            self.update(|r| {
                let v = r.restore.get_or_insert_default();
                // Everything known about the guest was about the attempt before,
                // which kept its own copy. This one is the origin's again.
                v.phase = "copying".into();
                v.resumed_at = None;
                v.resumed_unix_ms = None;
                v.rekeyed_at = None;
                v.manifest = Value::Null;
                v.resume_uptime_ns = None;
                v.resume_uptime_max_ns = None;
                v.journal_cursor = None;
                v.verified_at = None;
                v.clock = Default::default();
                v.attempts.push(crate::restore::Attempt {
                    number,
                    started_at: started,
                    result: "running".into(),
                    ..Default::default()
                });
                r.access = None;
                r.boots.clear();
                r.applications.clear();
                r.engines.clear();
                r.resets = 0;
                r.reset_log = 0;
                r.guest_shutdown = None;
                // Its QEMU writes a new stream from the start.
                r.journal_cut = None;
                r.serial_cut = None;
                r.event(format!("restore attempt {number} of {attempts}"));
            })?;
            let mut running = false;
            let mut end = None;
            let failed = match self.copy(&files, &target, last) {
                Err(why) => Some(why),
                Ok(()) => {
                    let mut vm = self.run_vm(Some(number))?;
                    running = vm.running;
                    let why = vm.failed.take();
                    end = Some(vm);
                    why
                }
            };
            if running {
                return Ok(end);
            }
            let why = failed.unwrap_or_else(|| Reason {
                code: reason::LAUNCH_FAILED.into(),
                message: "QEMU ended before the guest was up".into(),
                problems: Vec::new(),
            });
            let over = matches!(why.code.as_str(), reason::CANCELLED | reason::LEASE_EXPIRED);
            let evidence = self.keep_evidence(number);
            let text = format!("restore attempt {number} {}: {}", why.code, why.message);
            log(&self.paths, &text);
            let again = !last && reason::retried(&why.code);
            let _ = self.update(|r| {
                // Copied, and left at the top as the last attempt's: another
                // one empties it there when it begins.
                let (boots, applications, resets) = (r.boots.clone(), r.applications.clone(), r.resets);
                if let Some(v) = &mut r.restore {
                    let clock = v.clock.clone();
                    if !again {
                        v.phase = "failed".into();
                    }
                    if let Some(a) = v.attempts.last_mut() {
                        a.result = if over { "stopped" } else { "failed" }.into();
                        a.ended_at = Some(now());
                        a.reason = Some(why.clone());
                        a.evidence = evidence;
                        a.boots = boots;
                        a.applications = applications;
                        a.resets = resets;
                        a.clock = clock;
                    }
                }
                r.event(text);
                if !again {
                    r.failure = Some(Failure {
                        code: match why.code.as_str() {
                            reason::APP_UNSTABLE => "restore_unstable",
                            c @ (reason::CANCELLED
                            | reason::LEASE_EXPIRED
                            | reason::ISOLATION_UNCONFIRMED
                            | reason::DRIVE_SWAPPED) => c,
                            _ => "restore_failed",
                        }
                        .into(),
                        message: if attempts > 1 && !over {
                            format!("attempt {number} of {attempts}: {}", why.message)
                        } else {
                            why.message.clone()
                        },
                    });
                }
            });
            if !again {
                return Ok(end);
            }
        }
        Ok(None)
    }

    /// Fill the session's directory from the snapshot. The last copy lets the
    /// snapshot go, so it can be removed while its guest runs.
    fn copy(&mut self, files: &[PathBuf], target: &Path, last: bool) -> std::result::Result<(), Reason> {
        if let Some(why) = self.ended() {
            return Err(why);
        }
        let (dir, lease_at) = (self.paths.dir.clone(), self.lease_at);
        let cancelled = move || lease_over(lease_at) || read_record(&dir).is_ok_and(|r| r.stop_requested_at.is_some());
        let done = store::copy_files(files, target, &cancelled);
        if last {
            self.snapshot_lock = None;
        }
        match done {
            Ok(d) => {
                self.attempt(|v, a| {
                    v.phase = "loading".into();
                    a.copy_method = Some(d.method.to_string());
                    a.copy_bytes = Some(d.bytes);
                    a.copy_ms = Some(d.ms);
                });
                Ok(())
            }
            Err(e) => Err(self.ended().unwrap_or_else(|| {
                let code = if e.code == reason::INSUFFICIENT_SPACE {
                    reason::INSUFFICIENT_SPACE
                } else {
                    reason::COPY_FAILED
                };
                reason_of(code, &e)
            })),
        }
    }

    /// Put a failed attempt's logs aside, since the next one writes the same
    /// files.
    fn keep_evidence(&self, number: u32) -> Option<PathBuf> {
        let dir = self.paths.attempt(number);
        private_dir(&dir).ok()?;
        let p = &self.paths;
        for f in [&p.serial_log, &p.diag_log, &p.events_log, &p.launcher_log] {
            let Some(name) = f.file_name() else { continue };
            if f.exists() && fs::rename(f, dir.join(name)).is_err() {
                // From the runtime directory, which is another filesystem.
                let _ = fs::copy(f, dir.join(name));
                let _ = fs::remove_file(f);
            }
        }
        Some(dir)
    }

    /// The ports this session was given, still free. A copy can take long
    /// enough for another program to take one, and QEMU's own words for that
    /// would pass for a snapshot that does not load.
    fn ports_free(&self) -> std::result::Result<(), Reason> {
        let e = &self.current.endpoints;
        let mut all: Vec<(String, String, u16)> = Vec::new();
        if let Some((a, p)) = e["vnc"].as_str().and_then(|v| v.rsplit_once(':')) {
            all.push(("tcp".into(), a.into(), p.parse().unwrap_or(0)));
        }
        for f in e["forwards"].as_array().into_iter().flatten() {
            if let (Some(proto), Some(a), Some(p)) = (
                f["protocol"].as_str(),
                f["host_address"].as_str(),
                f["host_port"].as_u64(),
            ) {
                all.push((proto.into(), a.into(), p as u16));
            }
        }
        for (proto, addr, port) in all {
            let free = if proto == "udp" {
                udp_free(&addr, port)
            } else {
                tcp_free(&addr, port)
            };
            if port != 0 && !free {
                return Err(Reason {
                    code: reason::PORT_IN_USE.into(),
                    message: format!("{proto} port {port} was taken by something else before QEMU could use it"),
                    problems: Vec::new(),
                });
            }
        }
        Ok(())
    }

    /// Let a loaded guest go on: drop the state from its copy, which gives the
    /// space back, and run it.
    fn resume(&mut self, started: Instant) -> std::result::Result<(), Reason> {
        let go = || -> Result<(String, u64)> {
            let mut q = Qmp::connect(&self.paths.qmp, Duration::from_secs(5))?;
            q.set_timeout(Duration::from_secs(60));
            if let Some(tag) = self.current.session_env.get("LOADVM") {
                let said = q.hmp(&format!("delvm {tag}"))?;
                if !said.is_empty() {
                    return Err(Error::new(Status::GuestFailure, "load_failed", said));
                }
            }
            q.execute("cont", None)?;
            // Now, and not after what follows, or what the guest does meanwhile
            // would pass for the origin's.
            let unix_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let at = now();
            if self
                .current
                .restore
                .as_ref()
                .is_some_and(|v| v.network_changed.is_some())
            {
                // The guest still has the address and the routes QEMU's DHCP
                // gave it on the other network, and nothing in it would ask
                // again for hours: isolated, those have no gateway and no name
                // server. Its cable pulled and put back, connman asks at once
                // (Engine OS 5.4.0, MPC 3.11.0). With the guest running, or it
                // would only ever see the cable in.
                q.execute("set_link", Some(json!({ "name": "net0", "up": false })))?;
                std::thread::sleep(Duration::from_secs(2));
                q.execute("set_link", Some(json!({ "name": "net0", "up": true })))?;
            }
            let s = q.execute("query-status", None)?;
            if s["running"] != true {
                return Err(Error::new(
                    Status::GuestFailure,
                    "load_failed",
                    format!("the guest did not resume: {}", s["status"]),
                ));
            }
            Ok((at, unix_ms))
        };
        let (at, unix_ms) = go().map_err(|e| reason_of(reason::LOAD_FAILED, &e))?;
        let load_ms = started.elapsed().as_millis() as u64;
        let _ = self.update(|r| {
            let Some(v) = &mut r.restore else { return };
            v.resumed_at = Some(at.clone());
            v.resumed_unix_ms = Some(unix_ms);
            if let Some(a) = v.attempts.last_mut() {
                a.resumed_at = Some(at.clone());
                a.load_ms = Some(load_ms);
            }
            // The boot and the application came with the snapshot. This session
            // did not boot them, and says so.
            if let Some(b) = &v.baseline {
                r.boots = vec![Boot {
                    boot_id: b.boot_id.clone(),
                    first_seen: at.clone(),
                    inherited: true,
                    origin_session: Some(v.origin_session.clone()),
                }];
                if let Some(a) = &b.app {
                    let seen = AppSeen {
                        boot_id: b.boot_id.clone(),
                        pid: a.pid,
                        start_ticks: a.start_ticks,
                        exe: a.exe.clone(),
                        first_seen: at.clone(),
                        inherited: true,
                    };
                    if r.summary["device"] == "engine" {
                        r.engines = vec![seen.clone()];
                    }
                    r.applications = vec![seen];
                }
            }
            let (snapshot, origin) = (v.snapshot.clone(), v.origin_session.clone());
            r.event(format!("resumed from snapshot {snapshot} of session {origin}"));
        });
        Ok(())
    }

    /// The restore holds: the layer is a layer, and the session runs. The layer
    /// first, so no session runs on one that says it is unfinished. Until the
    /// record says running a stop still wins, and the caller takes the layer
    /// away again.
    fn settled(&mut self) -> std::result::Result<(), Reason> {
        if let Some(why) = self.ended() {
            return Err(why);
        }
        let layer = self.current.disks.clone().filter(|d| d.mode == DiskMode::Layer);
        let layer = layer.and_then(|d| d.directory);
        let say = |state| match &layer {
            Some(dir) => store::LayerFile::read(dir).and_then(|mut l| {
                l.state = state;
                l.write(dir)
            }),
            None => Ok(()),
        };
        say(store::LayerState::Ready).map_err(|e| reason_of(reason::COPY_FAILED, &e))?;
        let done = self.commit_running();
        if done.is_err() {
            // Should this process die before it has removed it.
            let _ = say(store::LayerState::Restoring);
        }
        done
    }

    /// The layer's mode becomes the default once a guest runs on it with that,
    /// and not before: a start that fails leaves an isolated layer isolated.
    fn layer_mode_follows(&self) {
        let layer = self.current.disks.as_ref().filter(|d| d.mode == DiskMode::Layer);
        let Some(dir) = layer.and_then(|d| d.directory.as_ref()) else {
            return;
        };
        let mode = self.current.network.mode;
        let written = store::LayerFile::read(dir).and_then(|mut l| {
            if l.network == Some(mode) {
                return Ok(());
            }
            l.network = Some(mode);
            l.write(dir)
        });
        if let Err(e) = written {
            log(&self.paths, &format!("recording the layer's network: {}", e.message));
        }
    }

    fn commit_running(&mut self) -> std::result::Result<(), Reason> {
        let lease_at = self.lease_at;
        self.update(|r| {
            if r.stop_requested_at.is_some() || lease_over(lease_at) {
                return;
            }
            if let Some(v) = &mut r.restore {
                v.phase = "resumed".into();
                if let Some(a) = v.attempts.last_mut() {
                    a.result = "ok".into();
                }
            }
            r.state = SessionState::Running;
        })
        .map_err(|e| reason_of(reason::COPY_FAILED, &e))?;
        if self.current.state != SessionState::Running {
            return Err(self.ended().unwrap_or_else(|| Reason {
                code: reason::CANCELLED.into(),
                message: "stopped during the restore".into(),
                problems: Vec::new(),
            }));
        }
        // The attempts it was kept for will not be needed.
        self.snapshot_lock = None;
        Ok(())
    }

    /// Whether the QEMU that runs opened the very images that were vetted and
    /// locked. It opens them by name, after the last look anyone took.
    fn drives_open(&self, peer: Option<i32>) -> std::result::Result<(), String> {
        if self.current.drives.is_empty() {
            return Ok(());
        }
        let pid = peer.ok_or("which process serves QMP cannot be told, so its files are not known")?;
        let expected: Vec<drive::Expected> = (self.current.drives.iter().zip(&self.drive_locks))
            .map(|(d, fd)| drive::Expected {
                path: d.path.clone(),
                dev: d.device,
                ino: d.inode,
                writable: d.writes == Writes::File,
                inherited: *fd,
            })
            .collect();
        drive::confirm_open(pid, &expected)
    }

    fn launcher(&self) -> Result<Command> {
        let open_log = || {
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&self.paths.launcher_log)
                .map_err(|e| Error::io("opening", &self.paths.launcher_log, e))
        };
        let record = &self.current;
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(self.repo.run_instance()).args(["--name", &record.instance]);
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
        // Ports given to this session because a neighbour has the instance's.
        for kind in record.endpoints["allocated"].as_array().into_iter().flatten() {
            let kind = kind.as_str().unwrap_or_default();
            let Some(port) = record.endpoints[kind]
                .as_str()
                .and_then(|e| e.rsplit(':').next())
                .and_then(|p| p.parse::<u16>().ok())
            else {
                continue;
            };
            match kind {
                "ssh" => cmd.args(["--ssh-port", &port.to_string()]),
                "vnc" => cmd.args(["--vnc-display", &(port - 5900).to_string()]),
                _ => cmd.args(["--engine-vnc-port", &port.to_string()]),
            };
        }
        cmd.stdin(Stdio::null()).stdout(open_log()?).stderr(open_log()?);
        let locks: Vec<RawFd> = [Some(self.instance_lock), self.disk_lock.as_ref().map(|l| l.fd())]
            .into_iter()
            .flatten()
            .chain(self.drive_locks.iter().copied())
            .collect();
        // Nobody is left to end a leased VM once its supervisor is killed, so
        // the kernel does it, with SIGTERM, on which QEMU still flushes its
        // images. The setting outlives exec, and the launcher scripts exec all
        // the way to QEMU. It goes by the thread that forked and not by the
        // process, so every launch, a restore's attempts too, has to be spawned
        // from the supervisor's main thread, as run_vm does. Linux alone has it.
        #[cfg(target_os = "linux")]
        let leased_to = self.lease_at.map(|_| std::process::id() as i32);
        // SAFETY: fcntl, prctl and getppid are async-signal-safe. QEMU holds the
        // instance and its disks for as long as it runs, whatever happens to
        // this process.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if let Some(supervisor) = leased_to {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // One that died before that sends nothing any more.
                    if libc::getppid() != supervisor {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                }
                for fd in &locks {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(cmd)
    }

    /// Run the launcher and follow QEMU until it exits. For a restore attempt,
    /// also resume the guest and, when asked, see that its application lasts.
    fn run_vm(&mut self, attempt: Option<u32>) -> Result<VmEnd> {
        let paths = self.paths.clone();
        let started = Instant::now();
        let mut failed: Option<Reason> = None;
        if attempt.is_some()
            && let Err(why) = self.ports_free()
        {
            return Ok(VmEnd::without(why));
        }
        let spawned = self.launcher().and_then(|mut c| {
            c.spawn()
                .map_err(|e| Error::internal("launcher_spawn_failed", e.to_string()))
        });
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) if attempt.is_some() => return Ok(VmEnd::without(reason_of(reason::LAUNCH_FAILED, &e))),
            Err(e) => return Err(e),
        };
        let pid = child.id() as i32;
        let qemu = process::identify(pid);
        // From here on QEMU runs, so nothing may end this loop but QEMU's exit:
        // a record that cannot be read or written (a full disk, say) is logged
        // and worked around, never a reason to leave QEMU holding the instance.
        // The lease deadline is taken once, so a record that cannot be read
        // later cannot postpone it, and QEMU is only ever signalled through the
        // child this process owns, never through a PID read back from the record.
        if let Err(e) = self.update(|r| {
            r.qemu = qemu.clone();
            r.event(format!("launcher started as pid {pid}"));
        }) {
            log(&paths, &format!("recording the launcher: {}", e.message));
        }
        log(&paths, &format!("launcher pid {pid}"));

        let deadline = started + Duration::from_secs(self.current.options.start_timeout.max(5));
        let mut stop_sent = false;
        // QMP answers; `running` is the session's state, which a restore reaches
        // only once its checks pass.
        let mut up = false;
        let mut running = false;
        let mut events: Option<Qmp> = None;
        let mut events_retry = Instant::now();
        let mut follower = Follower::new();
        let mut stream = StreamCap::new();
        let (serial_max, mut serial_next) = (serial_cap(), Instant::now());
        let mut releaser = crate::input::Releaser::default();
        let mut clock = attempt.map(|_| crate::collect::ClockTail::new(&paths.diag_log));
        let mut clock_next = Instant::now();
        let mut checks: Option<std::thread::JoinHandle<std::result::Result<(), Reason>>> = None;
        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break status;
            }
            if let Err(e) = self.reread() {
                log(&paths, &format!("reading the record: {}", e.message));
            }
            // The lease is the supervisor's to enforce, so it holds whatever happened
            // to the client that set it.
            if !self.lease_fired && lease_over(self.lease_at) {
                self.lease_fired = true;
                log(&paths, "lease expired");
                let _ = self.update(|r| {
                    r.stop_requested_at.get_or_insert_with(now);
                    if r.failure.is_none() {
                        r.failure = Some(Failure {
                            code: "lease_expired".into(),
                            message: format!(
                                "the {} s lease ran out and the supervisor stopped the VM",
                                r.lease.as_ref().map_or(0, |l| l.seconds)
                            ),
                        });
                    }
                    if r.state == SessionState::Running {
                        r.state = SessionState::Stopping;
                    }
                    r.event("lease expired; stopping");
                });
                if running {
                    end_qemu(&mut child, events.as_mut(), &paths);
                } else {
                    let _ = child.kill();
                }
                continue;
            }
            if self.current.stop_requested_at.is_some() && !running && !stop_sent {
                // A stop while starting: nothing is up to power down cleanly.
                // SAFETY: the child is unreaped, so its PID is still its own.
                unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
                stop_sent = true;
            }
            if !up
                && let Some(Up {
                    mut qmp,
                    status,
                    accel,
                    version,
                }) = qmp_up(&paths, pid)
            {
                up = true;
                let exe_now = process::identify(pid);
                // Before anything says that the session runs.
                let peer = qmp.peer();
                let mut unconfirmed = isolation(&self.current, pid, peer)
                    .map_err(|why| (reason::ISOLATION_UNCONFIRMED, why))
                    .and_then(|()| self.drives_open(peer).map_err(|why| (reason::DRIVE_SWAPPED, why)))
                    .err();
                let mismatch = self
                    .current
                    .options
                    .require_accel
                    .as_ref()
                    .filter(|want| accel.as_deref() != Some(want.as_str()))
                    .cloned();
                // It was started paused, and a restore resumes by itself.
                if attempt.is_none()
                    && unconfirmed.is_none()
                    && mismatch.is_none()
                    && (is_isolated(&self.current) || !self.current.drives.is_empty())
                    && let Err(e) = {
                        self.guest_ran = true;
                        qmp.execute("cont", None)
                    }
                {
                    let code = match is_isolated(&self.current) {
                        true => reason::ISOLATION_UNCONFIRMED,
                        false => reason::LAUNCH_FAILED,
                    };
                    unconfirmed = Some((code, format!("the guest did not begin to run: {}", e.message)));
                }
                // Before the record says running, which is what `start` waits for.
                if attempt.is_none()
                    && unconfirmed.is_none()
                    && mismatch.is_none()
                    && self.current.stop_requested_at.is_none()
                {
                    self.layer_mode_follows();
                }
                // A required accelerator that is missing is a failure from the first
                // moment the record says anything about QEMU being up.
                let _ = self.update(|r| {
                    if let Some(q) = exe_now.clone() {
                        r.qemu = Some(q);
                    }
                    r.accel_actual = accel.clone();
                    r.qemu_version = version.clone();
                    if let Some((code, why)) = &unconfirmed {
                        r.failure = Some(Failure {
                            code: code.to_string(),
                            message: why.clone(),
                        });
                    } else if let Some(want) = &mismatch {
                        r.failure = Some(Failure {
                            code: "accel_unavailable".into(),
                            message: format!(
                                "{want} was required and QEMU reports {}",
                                accel.as_deref().unwrap_or("none")
                            ),
                        });
                        r.stop_requested_at.get_or_insert_with(now);
                    } else if r.stop_requested_at.is_none() && attempt.is_none() {
                        r.state = SessionState::Running;
                    }
                    r.event(format!(
                        "QMP up, guest {status}, accelerator {}",
                        accel.as_deref().unwrap_or("unknown")
                    ));
                });
                log(&paths, &format!("QMP up ({status}), accel {accel:?}"));
                if let Some((code, why)) = unconfirmed {
                    // At once: its guest may have a network, or a file, that it
                    // must not have.
                    // The one a wrapper started would outlive the wrapper.
                    if let Some(p) = peer.filter(|p| *p != pid) {
                        // SAFETY: it answered on this session's own socket, and
                        // that connection is still open.
                        unsafe { libc::kill(p, libc::SIGKILL) };
                    }
                    let _ = child.kill();
                    log(&paths, &why);
                    if attempt.is_some() {
                        failed = Some(Reason {
                            code: code.into(),
                            message: why,
                            problems: Vec::new(),
                        });
                    }
                    continue;
                }
                // The monitor serves one client at a time.
                drop(qmp);
                if mismatch.is_some() {
                    quit_or_kill(&mut child, &paths);
                    continue;
                }
                let Some(number) = attempt else {
                    running = true;
                    continue;
                };
                if self.current.stop_requested_at.is_some() {
                    continue;
                }
                // Listening before the guest runs, or a reset right after it
                // would pass for the boot it was resumed in.
                events = Qmp::connect(&paths.qmp_events, Duration::from_secs(2)).ok();
                let next = match (self.resume(started), self.current.options.observe) {
                    (Err(why), _) => Err(why),
                    (Ok(()), None) => self.settled().map(|()| running = true),
                    (Ok(()), Some(secs)) => {
                        self.attempt(|v, _| v.phase = "preparing".into());
                        let (repo, id) = (self.repo.clone(), self.id.to_string());
                        checks = Some(std::thread::spawn(move || {
                            check_restored(&repo, &id, number, Duration::from_secs(secs))
                        }));
                        Ok(())
                    }
                };
                if let Err(why) = next {
                    failed = Some(why);
                    quit_or_kill(&mut child, &paths);
                }
                continue;
            }
            if !up && Instant::now() >= deadline {
                let _ = child.kill();
                let late = format!("QMP did not come up within {} s", self.current.options.start_timeout);
                if attempt.is_some() {
                    failed = Some(Reason {
                        code: reason::LOAD_FAILED.into(),
                        message: late,
                        problems: Vec::new(),
                    });
                } else {
                    let _ = self.update(|r| {
                        r.failure = Some(Failure {
                            code: "start_timeout".into(),
                            message: late,
                        });
                    });
                }
                break child
                    .wait()
                    .map_err(|e| Error::internal("wait_failed", e.to_string()))?;
            }
            if up {
                if checks.as_ref().is_some_and(|c| c.is_finished())
                    && let Some(c) = checks.take()
                {
                    let result = c.join().unwrap_or_else(|_| {
                        Err(Reason {
                            code: reason::APP_UNSTABLE.into(),
                            message: "the check of the restored guest crashed".into(),
                            problems: Vec::new(),
                        })
                    });
                    match result.and_then(|()| self.settled()) {
                        Ok(()) => running = true,
                        Err(why) => {
                            failed = Some(why);
                            quit_or_kill(&mut child, &paths);
                            continue;
                        }
                    }
                }
                // A snapshot whose maker is gone leaves the guest paused.
                if let Some(op) = self.current.operation.clone()
                    && (op.abandoned || op.by.as_ref().is_none_or(|p| !process::alive(p)))
                {
                    crate::snapshot::undo(&paths, &op);
                }
                releaser.tick(&paths, &self.current, events.as_mut());
                if Instant::now() >= serial_next {
                    let ok = self.hold_serial_log(serial_max);
                    serial_next = Instant::now() + Duration::from_secs(if ok { 1 } else { 60 });
                }
                if let Some(cut) = stream.tick(&paths, events.as_mut()) {
                    let done = self.update(|r| {
                        r.event(format!("journal stream ended at its limit, {} bytes", cut.bytes));
                        r.journal_cut = Some(cut);
                    });
                    stream.recorded = done.is_ok();
                }
                if events.as_ref().is_some_and(Qmp::is_lost) {
                    events = None;
                }
                // Follow QMP events on the second monitor, so the first stays free
                // for stop, inspect and screenshots, and the guest journal once
                // access is prepared, until QEMU exits.
                if events.is_none() && Instant::now() >= events_retry {
                    events = Qmp::connect(&paths.qmp_events, Duration::from_secs(2)).ok();
                    events_retry = Instant::now() + Duration::from_secs(2);
                }
                match events.as_mut().map(|q| q.next_event(Duration::from_millis(250))) {
                    Some(Ok(Some(ev))) => on_qmp_event(&paths, &ev),
                    Some(Ok(None)) => {}
                    Some(Err(_)) => events = None,
                    None => std::thread::sleep(Duration::from_millis(250)),
                }
                follower.tick(&paths, &self.current);
                if let Some(tail) = &mut clock
                    && Instant::now() >= clock_next
                    && self.current.restored().is_some_and(|v| v.rekeyed_at.is_some())
                {
                    clock_next = Instant::now() + Duration::from_secs(2);
                    let steps = tail.poll();
                    if !steps.is_empty() {
                        let _ = self.update(|r| {
                            for s in &steps {
                                r.event(format!("guest clock stepped by {} ms", s.by_ms));
                            }
                            if let Some(v) = &mut r.restore {
                                crate::guest::note_steps(&mut v.clock, steps);
                            }
                        });
                    }
                }
                continue;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        follower.stop();
        // Events QEMU sent on its way out.
        if let Some(q) = events.as_mut() {
            while let Ok(Some(ev)) = q.next_event(Duration::from_millis(50)) {
                on_qmp_event(&paths, &ev);
            }
        }
        log(&paths, &format!("launcher exited: {status}"));
        if attempt.is_some() && !running {
            let over = self.ended();
            // Before the thread is waited for, so it finds its attempt over.
            self.attempt(|_, a| a.result = "failed".into());
            let checked = checks.and_then(|c| c.join().ok()).and_then(|r| r.err());
            failed = over.or(failed).or_else(|| {
                let tail = last_lines(&paths.launcher_log);
                Some(Reason {
                    code: if self.current.restore.as_ref().is_some_and(|v| v.resumed_at.is_some()) {
                        reason::APP_UNSTABLE
                    } else if up {
                        reason::LOAD_FAILED
                    } else {
                        load_or_launch(&tail)
                    }
                    .into(),
                    message: if tail.is_empty() {
                        format!("QEMU exited with {status}")
                    } else {
                        tail
                    },
                    problems: checked.map(|c| vec![c.message]).unwrap_or_default(),
                })
            });
        }
        Ok(VmEnd {
            status,
            running,
            failed,
        })
    }

    /// Keep serial.log to its limit. Under the record's lock, since where the
    /// guest's last reset is in the log goes with it.
    fn hold_serial_log(&mut self, cap: u64) -> bool {
        let log_file = self.paths.serial_log.clone();
        if fs::metadata(&log_file).map_or(0, |m| m.len()) < cap {
            return true;
        }
        let mut failed = None;
        let _ = self.update(|r| match cut_serial_log(&log_file, cap, r.reset_log) {
            Ok((bytes, mark)) => {
                r.reset_log = mark;
                let c = r.serial_cut.get_or_insert_default();
                c.at = now();
                c.bytes += bytes;
                if c.bytes == bytes {
                    r.event(format!(
                        "serial.log reached its limit, {bytes} bytes taken out of its middle"
                    ));
                }
            }
            Err(e) => failed = Some(e),
        });
        if let Some(e) = &failed {
            log(&self.paths, &format!("cutting serial.log: {e}"));
        }
        failed.is_none()
    }

    /// Record how the session ended and clear up after it.
    fn finish(&mut self, end: Option<VmEnd>) -> Result<()> {
        let paths = self.paths.clone();
        let running = end.as_ref().is_some_and(|e| e.running);
        let status = end.as_ref().map(|e| e.status);
        let tail = last_lines(&paths.launcher_log);
        if paths.serial_log.starts_with(&paths.runtime) {
            let _ = fs::copy(&paths.serial_log, paths.dir.join("serial.log"));
        }
        if paths.diag_log.starts_with(&paths.runtime) {
            let _ = fs::copy(&paths.diag_log, &paths.journal_stream);
        }
        // Before the record, which a disk this copy filled may not take.
        if !running || self.current.disks.as_ref().is_some_and(|d| d.mode == DiskMode::Copy) {
            let (r, lock) = (self.current.clone(), self.disk_lock.take());
            if !self.guest_ran {
                take_back_drives(&r, lock.as_ref());
            }
            abandon_disks(self.repo, &r, lock);
        }
        let done = self.update(|r| {
            let after_stop = r.stop_requested_at.is_some();
            if let Some(status) = status {
                r.exit = Some(exit_of(status, after_stop));
            }
            r.state = if r.state == SessionState::Starting && !running {
                if r.failure.is_none() {
                    r.failure = Some(Failure {
                        code: if after_stop {
                            "cancelled".into()
                        } else {
                            "launch_failed".into()
                        },
                        message: if tail.is_empty() {
                            format!(
                                "the launcher exited with {}",
                                status.map_or("nothing".into(), |s| s.to_string())
                            )
                        } else {
                            tail.clone()
                        },
                    });
                }
                SessionState::Failed
            } else {
                // A guest that powers off and a window that is closed end QEMU
                // with 0, and so does a SIGTERM, which it handles.
                if r.failure.is_none()
                    && let Some(status) = status.filter(|s| !after_stop && !s.success())
                {
                    // What QEMU said, not the launcher's lines from before it.
                    let said: Vec<&str> = tail
                        .lines()
                        .filter(|l| !l.starts_with("===") && !l.is_empty())
                        .collect();
                    let mut message = format!("QEMU ended by itself with {status}");
                    if !said.is_empty() {
                        message += &format!(": {}", said.join("\n"));
                    }
                    r.failure = Some(Failure {
                        code: "qemu_failed".into(),
                        message,
                    });
                }
                if r.failure.is_some() {
                    SessionState::Failed
                } else {
                    SessionState::Exited
                }
            };
            r.interrupted = r.operation.take().or(r.interrupted.take());
            // Nothing is held in a guest that is gone.
            r.input = None;
            r.event(match status {
                Some(s) => format!("QEMU exited: {s}"),
                None => "ended before QEMU was started".into(),
            });
        });
        remove_runtime(&paths, self.id);
        let _ = fs::remove_dir_all(&paths.tmp);
        done.map(|_| ())
    }
}

/// Prepare access to a restored guest and see that its application lasts the
/// window. Runs beside the supervisor's loop, for one attempt.
fn check_restored(repo: &Repo, id: &str, attempt: u32, window: Duration) -> std::result::Result<(), Reason> {
    let paths = find(repo, id).map_err(|e| reason_of(reason::ACCESS_FAILED, &e))?.paths;
    crate::guest::prepare(
        repo,
        id,
        crate::guest::PrepareRequest {
            timeout: RESTORE_ACCESS,
            identity: None,
            set_clock: false,
            attempt: Some(attempt),
        },
    )
    .map_err(|e| {
        reason_of(
            match e.code.as_str() {
                reason::MANIFEST_MISMATCH => reason::MANIFEST_MISMATCH,
                // Access worked by then.
                reason::CLOCK_NOT_SET => reason::CLOCK_NOT_SET,
                _ => reason::ACCESS_FAILED,
            },
            &e,
        )
    })?;
    // An application that is stable after a reboot is a new one, which nothing
    // here compares with the snapshot's.
    let same_boot = |r: &Record| match r.restored() {
        Some(_) => Ok(()),
        None => Err(Reason {
            code: reason::APP_UNSTABLE.into(),
            message: "the guest booted again after it was resumed".into(),
            problems: Vec::new(),
        }),
    };
    let r = update_attempt(&paths, Some(attempt), |r| {
        if let Some(v) = &mut r.restore {
            v.phase = "observing".into();
        }
    })
    .map_err(|e| reason_of(reason::APP_UNSTABLE, &e))?;
    same_boot(&r)?;
    let checked = crate::health::health(
        repo,
        id,
        crate::health::HealthRequest {
            observe: window,
            interval: Duration::from_secs(1),
            unit: None,
            require_stable_app: true,
            require_stable_engine: false,
            stale_after: Duration::from_secs(3),
            require: Vec::new(),
            attempt: Some(attempt),
        },
    );
    // A window that did not hold is an error with the report in its details,
    // which is the evidence somebody will look for.
    let nothing = Value::Null;
    let report = match &checked {
        Ok(v) => v,
        Err(e) => e.details.as_ref().unwrap_or(&nothing),
    };
    let dir = paths.attempt(attempt);
    if report["observations"].is_array() && private_dir(&dir).is_ok() {
        let _ = write_atomic(
            &dir.join("health.json"),
            &serde_json::to_vec_pretty(report).unwrap_or_default(),
        );
        let _ = update_attempt(&paths, Some(attempt), |r| {
            if let Some(a) = r.restore.as_mut().and_then(|v| v.attempts.last_mut()) {
                a.evidence = Some(dir.clone());
            }
        });
    }
    let Err(e) = &checked else {
        return read_record(&paths.dir)
            .map_err(|e| reason_of(reason::APP_UNSTABLE, &e))
            .and_then(|r| same_boot(&r));
    };
    let mut why = reason_of(reason::APP_UNSTABLE, e);
    for o in report["observations"].as_array().into_iter().flatten() {
        if !matches!(o["name"].as_str(), Some("restored_app" | "app_process")) {
            continue;
        }
        for p in o["detail"]["problems"].as_array().into_iter().flatten() {
            if let Some(p) = p.as_str().map(str::to_string)
                && !why.problems.contains(&p)
            {
                why.problems.push(p);
            }
        }
    }
    Err(why)
}

/// How long a restored guest gets to accept this session's key. A restore on a
/// loaded TCG host types a dozen lines at a slow console.
const RESTORE_ACCESS: Duration = Duration::from_secs(300);

/// Quit QEMU through QMP and kill it if that does not end it.
fn quit_or_kill(child: &mut Child, paths: &Paths) {
    if let Ok(mut q) = Qmp::connect(&paths.qmp, Duration::from_secs(2)) {
        let _ = q.execute("quit", None);
    }
    let until = Instant::now() + Duration::from_secs(5);
    while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
}

/// Whether what QEMU said on its way out is about the state it was to load.
fn load_or_launch(tail: &str) -> &'static str {
    let about_state = ["loadvm", "vmstate", "vm state", "snapshot", "load of migration"];
    if about_state.iter().any(|w| tail.to_lowercase().contains(w)) {
        reason::LOAD_FAILED
    } else {
        reason::LAUNCH_FAILED
    }
}

/// The end of the launcher's log, which is what QEMU said last.
fn last_lines(path: &Path) -> String {
    let text = fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

/// What a record says, corrected by what is actually running.
pub fn effective_state(r: &Record) -> SessionState {
    let qemu = r.qemu.as_ref().is_some_and(process::alive);
    if r.state.terminal() {
        // An ending recorded while the recorded QEMU still runs is not an end;
        // it stays reachable by stop.
        return if qemu { SessionState::Stopping } else { r.state };
    }
    if r.state == SessionState::Reserved && r.supervisor.is_none() && r.qemu.is_none() {
        return SessionState::Reserved;
    }
    let sup = r.supervisor.as_ref().is_some_and(process::alive);
    if sup || qemu {
        r.state
    } else if r.supervisor.is_none() && r.qemu.is_none() && age_secs(&r.updated_at) < 10 {
        // Created, or taken up from a reservation that may be much older, and
        // the supervisor not yet recorded. Nothing else writes the record then.
        r.state
    } else {
        SessionState::Lost
    }
}

pub(crate) fn age_secs(rfc3339: &str) -> u64 {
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
        "instance_locked": instance_locked(r),
    })
}

/// Whether anything uses the session's instance now: a live session's record
/// answers, and only when none does is the lock itself asked.
fn instance_locked(r: &Record) -> bool {
    let uses = |r: &Record| {
        let s = effective_state(r);
        !s.terminal() && s != SessionState::Reserved
    };
    uses(r)
        || r.paths.dir.parent().is_some_and(|root| {
            list_records(root)
                .iter()
                .any(|o| o.instance_dir == r.instance_dir && uses(o))
        })
        || InstanceLock::held(&r.instance_dir)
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

pub(crate) fn wait_gone(p: &ProcId, until: Instant) -> bool {
    while Instant::now() < until {
        if !process::alive(p) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !process::alive(p)
}

/// Wait for whoever holds the instance on past the end its record tells of: the
/// supervisor, which exits just after writing it, and a snapshot being made,
/// which finds out at its next step and has the instance shared until then.
/// Returns who still has it when the time is over, for a stop to report.
fn wait_released(r: &Record, until: Instant) -> Vec<String> {
    let until = until.max(Instant::now() + Duration::from_secs(2));
    let maker = r.operation.as_ref().or(r.interrupted.as_ref());
    let maker = maker.and_then(|o| o.by.as_ref()).map(|p| (p, "snapshot create"));
    let supervisor = r.supervisor.as_ref().map(|p| (p, "supervisor"));
    supervisor
        .into_iter()
        .chain(maker)
        // One this very process makes ends when it gets to it.
        .filter(|(p, _)| p.pid != std::process::id() as i32 && !wait_gone(p, until))
        .map(|(p, who)| format!("the session's {who}, pid {}, still holds the instance", p.pid))
        .collect()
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
    sweep_copies(&state_root(repo));
    let paths = r.paths.clone();
    let report = |steps: Vec<String>, already_stopped| StopReport {
        already_stopped,
        steps,
        elapsed_ms: started.elapsed().as_millis(),
    };
    if effective_state(&r).terminal() {
        // It may have ended a moment ago, with its supervisor still letting go.
        let held = wait_released(&r, deadline);
        sweep_copy(&paths.dir);
        let r = update(&paths, |r| {
            if !r.state.terminal() && !alive_any(r) {
                r.state = SessionState::Lost;
                r.event("found lost at stop");
            }
        })?;
        return Ok((r, report(held, true)));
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
                    // Tried again for as long as the guest has to power off: a
                    // monitor another client holds for a moment, or for the
                    // seconds a snapshot takes, is no reason to skip asking.
                    match qmp_command(&paths, "system_powerdown", graceful_until) {
                        Ok(_) => {
                            powerdown = true;
                            steps.push("system_powerdown".into());
                        }
                        Err(e) => {
                            let said = format!("system_powerdown failed: {}", e.message);
                            if steps.last() != Some(&said) {
                                steps.push(said);
                            }
                        }
                    }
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
                // So that a start straight after succeeds.
                steps.extend(wait_released(&cur, deadline));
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
                    sweep_copy(&paths.dir);
                    steps.extend(wait_released(&cur, deadline));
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

/// Mark sessions whose processes are all gone as lost and remove their sockets
/// and any copy of a snapshot they left. With `remove`, delete finished
/// sessions' records and logs too, all of them or the ones named. Every change
/// is decided again under the record's lock, so a session that has just written
/// its own exit keeps it.
pub fn prune(repo: &Repo, remove: bool, ids: &[String]) -> Result<Value> {
    let state = state_root(repo);
    for id in ids {
        find(repo, id)?;
    }
    let expired = sweep_reservations(&state);
    let copies = sweep_copies(&state);
    let mut lost = Vec::new();
    let mut finished = Vec::new();
    for r in list_records(&state) {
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
        if !remove || !(ids.is_empty() || ids.contains(&r.id)) {
            continue;
        }
        // A copy still there after the sweep has a holder, whatever the record
        // says about processes.
        if r.state.terminal() && !alive_any(&r) && !r.paths.disks().exists() {
            finished.push(r);
        } else if !ids.is_empty() {
            // Named ones all go or none does.
            return Err(Error::conflict(
                "session_running",
                format!("session {} has not finished; stop it first. Nothing was removed", r.id),
            )
            .with_details(json!({ "session": r.id, "state": effective_state(&r) })));
        }
    }
    let mut removed = Vec::new();
    for r in finished {
        remove_runtime(&r.paths, &r.id);
        fs::remove_dir_all(&r.paths.dir).map_err(|e| Error::io("removing", &r.paths.dir, e))?;
        crate::remote::serve::remove_outgoing(repo, &r.id);
        removed.push(r.id.clone());
    }
    Ok(json!({
        "lost": lost, "removed": removed, "expired_reservations": expired, "removed_copies": copies,
    }))
}

/// Remove a finished session's copy of a snapshot. Its own lock decides, which
/// QEMU holds for as long as it runs: the record can miss a QEMU whose
/// supervisor died between starting and recording it, and the PIDs of another
/// container always look dead. Nothing is written, so it works on a full disk.
fn sweep_copy(session_dir: &Path) -> bool {
    let dir = session_dir.join("disks");
    let real = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    // Not through a link, and not what a layer or a snapshot of that name would
    // be, should the state directory ever hold more than sessions.
    if !real(session_dir)
        || !real(&dir)
        || [store::What::Layer, store::What::Snapshot]
            .iter()
            .any(|w| fs::symlink_metadata(dir.join(w.file())).is_ok())
    {
        return false;
    }
    // Locks are not certain to reach across hosts that share a checkout.
    if read_record(session_dir).is_ok_and(|r| r.host["hostname"].as_str().is_some_and(|h| h != hostname())) {
        return false;
    }
    // A copy has its lock before its name and loses it last, so one without is
    // what a removal left, empty, or nothing QEngine made.
    if !fs::symlink_metadata(dir.join(store::LOCK_FILE)).is_ok_and(|m| m.is_file()) {
        return fs::remove_dir(&dir).is_ok();
    }
    store::lock_dir(&dir, true)
        .and_then(|lock| store::delete_locked(&dir, lock))
        .is_ok()
}

/// The same for every session under this state directory, going by what is on
/// disk, so a record that cannot be read does not keep a copy for good.
pub fn sweep_copies(state_root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state_root) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| check_id(&e.file_name().to_string_lossy()).is_ok())
        .filter(|e| sweep_copy(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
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
            if until == Until::Exited {
                wait_released(&r, started + timeout);
            }
            return Ok(r);
        }
        if until != Until::Exited && eff.terminal() {
            return Err(Error::new(
                Status::GuestFailure,
                "session_ended",
                format!("session {id} ended ({eff:?}) while waiting"),
            )
            .with_details(json!({ "failure": r.failure, "reason": last_reason(&r), "record": r })));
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
    fn a_console_log_keeps_both_ends() {
        let path = std::env::temp_dir().join(format!("qe-seriallog-{}", new_id().unwrap()));
        let text: String = (0..1000).map(|n| format!("line {n:04}\n")).collect();
        for (mark, at) in [(500, Some(500)), (9990, None), (3000, None), (0, Some(0))] {
            fs::write(&path, &text).unwrap();
            // As QEMU holds it.
            let mut qemu = OpenOptions::new().append(true).open(&path).unwrap();
            let (out, new) = cut_serial_log(&path, 8000, mark).unwrap();
            qemu.write_all(b"after\n").unwrap();
            let left = fs::read_to_string(&path).unwrap();
            assert_eq!(&left[..1000], &text[..1000]);
            assert!(left.contains(&format!(
                "\n[qengine: {out} bytes of this log were dropped here]\nline "
            )));
            assert!(left.ends_with("line 0999\nafter\n"));
            assert!(left.len() < 2200, "{}", left.len());
            match at {
                Some(at) => assert_eq!(new, at),
                // The same line as before, or the first one kept after it.
                None if mark == 9990 => assert!(left[new as usize..].starts_with("line 0999\n")),
                None => assert!(left[..new as usize].ends_with("dropped here]\n")),
            }
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn logs_are_flushed_once_for_each_change() {
        let root = std::env::temp_dir().join(format!("qe-logsync-{}", std::process::id()));
        let p = Paths::new(&root.join("state"), &root.join("run"), "aaaaaaaaaa");
        fs::create_dir_all(&p.dir).unwrap();
        let mut s = LogSync::default();
        assert_eq!(s.round(&p), 0, "nothing there yet");
        fs::write(&p.serial_log, "Booting").unwrap();
        fs::write(&p.events_log, "{}").unwrap();
        assert_eq!((s.round(&p), s.round(&p)), (2, 0));
        OpenOptions::new()
            .append(true)
            .open(&p.serial_log)
            .unwrap()
            .write_all(b" Linux")
            .unwrap();
        assert_eq!((s.round(&p), s.round(&p)), (1, 0));
        // A restore's next attempt writes a new file of the same name.
        fs::rename(&p.serial_log, p.dir.join("aside")).unwrap();
        assert_eq!(s.round(&p), 0);
        fs::write(&p.serial_log, "Booting Linux").unwrap();
        assert_eq!((s.round(&p), s.round(&p)), (1, 0));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lock_left_behind_with_its_directory_is_not_current() {
        let base = std::env::temp_dir().join(format!("qengine-lock-{}", std::process::id()));
        let dir = base.join("i");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = InstanceLock::acquire(&dir, LockMode::Exclusive).unwrap();
        assert!(lock.is_current(&dir));
        std::fs::rename(&dir, base.join("old")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!lock.is_current(&dir));
        std::fs::write(dir.join(".run.lock"), b"").unwrap();
        assert!(!lock.is_current(&dir));
        drop(lock);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_lease_ends_by_the_boot_clock() {
        let s = Duration::from_secs;
        let l = Lease {
            seconds: 900,
            expires_at: String::new(),
            expires_unix: 10_900,
        };
        assert_eq!(lease_end(&l, s(10_001), s(50)), s(949));
        assert_eq!(lease_end(&l, s(20_000), s(50)), s(50));
        assert_eq!(lease_end(&l, s(3), s(50)), s(950));
        assert!(!lease_over(None) && lease_over(Some(Duration::ZERO)));
        assert!(!lease_over(Some(boot_clock() + s(60))));
    }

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
        assert_eq!(parse_duration("15m").unwrap().as_secs(), 900);
        assert_eq!(parse_duration("1h30m").unwrap().as_secs(), 5400);
        assert_eq!(parse_duration("45").unwrap().as_secs(), 45);
        for bad in ["", "m", "5x", "10m5", "-3s"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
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
