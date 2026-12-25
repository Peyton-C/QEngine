//! What a session records about its disks, about a snapshot being made from it
//! and about the snapshot it was restored from.
//!
//! Only types and the rules that belong to them. A restored guest still holds
//! what its origin put into it, its boot_id, its keys, its restart counts, so a
//! restored session says throughout that it is one, and what it holds from
//! before is marked as the origin's. docs/CLI.md says which of these fields a
//! consumer may rely on.

use crate::process::ProcId;
use crate::session::{AppSeen, Boot, Nic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// How a session's guest came to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Boot,
    /// Resumed from a snapshot. Never reported as a boot.
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockMode {
    #[default]
    Exclusive,
    Shared,
}

/// Where a session's writes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskMode {
    /// The instance's own images.
    #[default]
    Base,
    /// QEMU's temporary overlays, gone with the process.
    Ephemeral,
    /// A named layer, kept.
    Layer,
    /// A snapshot's overlays copied for this session, gone with it.
    Copy,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskFile {
    /// rootfs, data or sd today. An open list.
    pub role: String,
    /// The file QEMU writes to.
    pub path: PathBuf,
    /// The base image under it, None when it is the base image itself.
    pub base: Option<PathBuf>,
    /// instance: one of the instance's own disks.
    pub source: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Disks {
    pub mode: DiskMode,
    pub layer: Option<String>,
    /// Whether this start made the layer, rather than reopening it.
    pub layer_created: bool,
    /// The directory of the overlays, None for base and ephemeral.
    pub directory: Option<PathBuf>,
    pub files: Vec<DiskFile>,
    pub instance_lock: LockMode,
}

/// A snapshot being made. In the record from before the guest is paused until
/// it is known to run again, so whoever finds the maker dead can undo it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Operation {
    /// snapshot_create.
    pub kind: String,
    pub name: String,
    pub tag: String,
    /// The unpublished directory, removed by an undo.
    pub partial: Option<PathBuf>,
    pub by: Option<ProcId>,
    /// Whether the guest ran before, and so whether an undo resumes it. None
    /// until it has been asked.
    pub was_running: Option<bool>,
    /// What it will take of the filesystem of the session's disks and of the
    /// snapshot's, counted by others that check for space.
    pub state_bytes: u64,
    pub copy_bytes: u64,
    /// The maker gave up and left the undoing to the supervisor.
    pub abandoned: bool,
    pub phase: String,
    pub started_at: String,
}

/// A snapshot made from this session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotMade {
    pub name: String,
    pub at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BaselineApp {
    pub pid: i32,
    pub start_ticks: u64,
    pub exe: String,
    /// The process state letter, T when something stopped it.
    pub state: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thread {
    pub tid: i32,
    pub start_ticks: u64,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pcm {
    /// card0/pcm0p/sub0.
    pub id: String,
    pub owner_pid: Option<i32>,
    /// Whether its pointer moved between the looks.
    pub moving: bool,
}

/// The guest just before it was paused for a snapshot, to hold a restored one
/// to. Only what was there in both of two looks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Baseline {
    pub taken_at: String,
    pub boot_id: String,
    pub uptime_ns: u64,
    pub journal_cursor: String,
    pub unit: Option<String>,
    pub n_restarts: Option<u32>,
    pub main_pid: Option<i32>,
    pub app: Option<BaselineApp>,
    pub threads: Vec<Thread>,
    pub pcms: Vec<Pcm>,
    /// The health collector's sequence and generation, when it ran.
    pub collector: Option<Value>,
    pub wall_offset_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockSet {
    pub at: String,
    pub before_ms: i64,
    pub after_ms: i64,
}

/// The guest's wall clock moving by itself, as timesyncd moves it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockStep {
    /// Host time it was noticed.
    pub at: String,
    pub by_ms: i64,
    /// Guest uptime of the first journal entry after it.
    pub uptime_ms: Option<u64>,
    /// journal, or measured when only the offset shows it.
    pub source: String,
}

/// Offsets are guest minus host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Clock {
    /// The first measurement, with the one that followed `set` in there.
    pub offset_ms: Option<i64>,
    pub measured_at: Option<String>,
    pub last_offset_ms: Option<i64>,
    pub last_measured_at: Option<String>,
    /// The step a caller asked for.
    pub set: Option<ClockSet>,
    pub steps: Vec<ClockStep>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Reason {
    pub code: String,
    pub message: String,
    pub problems: Vec<String>,
}

/// Why an attempt failed. A caller branches on these, so they stay.
pub mod reason {
    pub const COPY_FAILED: &str = "copy_failed";
    pub const INSUFFICIENT_SPACE: &str = "insufficient_space";
    pub const PORT_IN_USE: &str = "port_in_use";
    pub const LAUNCH_FAILED: &str = "launch_failed";
    pub const LOAD_FAILED: &str = "load_failed";
    pub const ACCESS_FAILED: &str = "access_failed";
    pub const MANIFEST_MISMATCH: &str = "manifest_mismatch";
    pub const APP_UNSTABLE: &str = "app_unstable";
    pub const CANCELLED: &str = "cancelled";
    pub const LEASE_EXPIRED: &str = "lease_expired";
    pub const CLOCK_NOT_SET: &str = "clock_not_set";
    pub const ACCEL_UNAVAILABLE: &str = "accel_unavailable";
    pub const ISOLATION_UNCONFIRMED: &str = "isolation_unconfirmed";
    pub const DRIVE_SWAPPED: &str = "drive_swapped";

    /// Whether another attempt could end differently.
    pub fn retried(code: &str) -> bool {
        matches!(code, ACCESS_FAILED | APP_UNSTABLE)
    }
}

/// One try at resuming the snapshot. Every one is kept.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Attempt {
    pub number: u32,
    pub started_at: String,
    pub copy_method: Option<String>,
    pub copy_bytes: Option<u64>,
    pub copy_ms: Option<u64>,
    /// From starting QEMU until the guest ran.
    pub load_ms: Option<u64>,
    pub resumed_at: Option<String>,
    pub ended_at: Option<String>,
    /// running, ok, failed or stopped.
    pub result: String,
    pub reason: Option<Reason>,
    /// Logs and health report, once the attempt has ended or been observed.
    pub evidence: Option<PathBuf>,
    pub boots: Vec<Boot>,
    pub applications: Vec<AppSeen>,
    pub resets: u32,
    pub clock: Clock,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Space {
    /// reflink or full.
    pub method: String,
    pub needed_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Restore {
    pub snapshot: String,
    pub created_at: String,
    pub origin_session: String,
    pub origin_channel: String,
    /// The named layer this restore goes into.
    pub layer: Option<String>,
    /// copying, loading, preparing, observing, resumed or failed.
    pub phase: String,
    /// When the guest last began to run from the snapshot, host time.
    pub resumed_at: Option<String>,
    pub resumed_unix_ms: Option<u64>,
    pub space: Space,
    pub baseline: Option<Baseline>,
    pub baseline_problem: Option<String>,
    /// Whether the origin's console had shown a prompt.
    pub prompt_seen: bool,
    /// The origin's hand-configured interface, which the guest still has.
    pub nic: Option<Nic>,
    /// The origin's network mode, when this session was asked for another.
    pub network_changed: Option<crate::network::Mode>,
    /// When the origin's keys stopped working. Until then its access is not
    /// this session's.
    pub rekeyed_at: Option<String>,
    pub manifest: Value,
    /// Guest uptime when it resumed. History at or before it is the origin's.
    pub resume_uptime_ns: Option<u64>,
    /// The latest that can have been, None for a restore from before it was kept.
    #[serde(default)]
    pub resume_uptime_max_ns: Option<u64>,
    /// Where the journal sent to the host starts.
    pub journal_cursor: Option<String>,
    /// When the application first passed the restore checks.
    pub verified_at: Option<String>,
    pub clock: Clock,
    pub attempts: Vec<Attempt>,
}
