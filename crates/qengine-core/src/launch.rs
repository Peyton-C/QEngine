//! Launch settings, resolved once, the way run_instance.sh and run_qemu.sh will.
//!
//! The launchers stay the only thing that starts QEMU. This module answers what
//! they will do with a given instance.env, caller environment and set of flags,
//! and where each value came from, without running them. It follows the scripts
//! in order:
//!
//! 1. run_instance.sh sources instance.env into a shell that already holds the
//!    caller's environment, applies --display and --gl/--no-gl, and exports a
//!    fixed list of keys. Its port flags win over the file the same way. Any
//!    other key reaches run_qemu.sh only if it was already in the caller's
//!    environment or is exported in the file, which is why INSTANCES.md tells
//!    people to write `export MEM=2048`.
//! 2. run_qemu.sh, arch_devices.sh and display_modes.sh fill every gap with a
//!    default chosen from the device, the architecture and the host.
//!
//! The expected QEMU argv is built from the same pieces, in run_qemu.sh's order,
//! so a test can hold this module and the script to each other.

use crate::drive;
use crate::envfile::EnvFile;
use crate::ext4;
use crate::host::Host;
use crate::network::{self, Mode as NetworkMode, Network};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The launcher's own default.
    Default,
    /// instance.env.
    Instance,
    /// The caller's environment.
    Environment,
    /// Set for this session by qengine.
    Session,
    /// A flag on this request.
    Override,
    /// Mapped from the LAUNCHER key that predates DISPLAY_MODE.
    Legacy,
    /// Worked out from other values or from the host.
    Derived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sourced<T> {
    pub value: T,
    pub source: Source,
}

fn sourced<T>(value: T, source: Source) -> Sourced<T> {
    Sourced { value, source }
}

#[derive(Debug, Clone, Serialize)]
pub struct Note {
    pub code: &'static str,
    pub message: String,
}

fn note(code: &'static str, message: impl Into<String>) -> Note {
    Note {
        code,
        message: message.into(),
    }
}

/// Keys run_qemu.sh and the files it sources read from the environment.
pub const LAUNCH_KEYS: &[&str] = &[
    "ACCEL",
    "ARCH",
    "AUDIODEV_BACKEND",
    "BUILD_DIR",
    "CPU",
    "DATA_IMG",
    "DEVICE",
    "DIAG_LOG",
    "DISPLAY_MODE",
    "ENGINE_VNC_PORT",
    "EXTRA_DRIVES",
    "GPU_MAX_OUTPUTS",
    "GUEST_NETWORK",
    "HOSTFWD",
    "HOST_SERVICES",
    "HOST_SERVICE_HELPER",
    "INITRD_IMG",
    "KERNEL_EXTRA_ARGS",
    "KERNEL_IMG",
    "LAYER_DIR",
    "LISTEN_ADDR",
    "LOADVM",
    "MEM",
    "MONTERO_SESSION",
    "QEMU_AUDIO",
    "QEMU_BIN",
    "QEMU_EXTRA_ARGS",
    "QMP_EVENT_SOCKET",
    "QMP_SOCKET",
    "RENDERNODE",
    "ROOTFS_IMG",
    "SCREEN",
    "SD_IMG",
    "SERIAL",
    "SERIAL_LOG",
    "SERIAL_SOCKET",
    "SMP",
    "SNAPSHOT",
    "SSH_PORT",
    "START_PAUSED",
    "VIRGL",
    "VNC_DISPLAY",
];

/// Keys a session sets, which instance.env must not also set: the file is
/// sourced after the environment is inherited, so its value would win.
pub const SESSION_KEYS: &[&str] = &[
    "DIAG_LOG",
    "EXTRA_DRIVES",
    "GUEST_NETWORK",
    "HOSTFWD",
    "HOST_SERVICES",
    "HOST_SERVICE_HELPER",
    "LAYER_DIR",
    "LISTEN_ADDR",
    "LOADVM",
    "MONTERO_SESSION",
    "QENGINE_SESSION",
    "QMP_EVENT_SOCKET",
    "QMP_SOCKET",
    "SERIAL_LOG",
    "SERIAL_SOCKET",
    "SNAPSHOT",
    "START_PAUSED",
];

/// Keys new_instance.sh records about the build. The launcher reads none of
/// them, apart from printing the firmware name and the recorded UUID.
pub const RECORD_KEYS: &[&str] = &[
    "AUDIO_CARD_NAME",
    "DRIVES_OFFERED",
    "FIRMWARE_IMG",
    "INSTANCE_NAME",
    "INTERNAL_DRIVE",
    "MONTERO",
    "PRODUCT_CODE",
    "ROOT_UUID",
];

/// Whether new_instance.sh records the key: one of RECORD_KEYS or the build
/// plan's (profile::PLAN_KEYS).
pub fn is_record_key(key: &str) -> bool {
    RECORD_KEYS.contains(&key) || crate::profile::PLAN_KEYS.contains(&key)
}

/// The key that predates DISPLAY_MODE, still mapped by run_instance.sh.
pub const LEGACY_KEYS: &[&str] = &["LAUNCHER"];

/// Variables run_instance.sh uses after sourcing instance.env, and shell
/// variables that change how anything after it runs. A file that assigns one
/// would change the launcher itself, so it is rejected rather than modelled.
pub const RESERVED_KEYS: &[&str] = &[
    "BASH_ENV",
    "BASHOPTS",
    "CDPATH",
    "DISPLAY_OVERRIDE",
    "ENGINE_VNC_PORT_OVERRIDE",
    "ENV",
    "ENV_FILE",
    "GLOBIGNORE",
    "HOME",
    "IFS",
    "INSTANCE_DIR",
    "INSTANCES_DIR",
    "NAME",
    "PATH",
    "PS4",
    "QEMU_DIR",
    "REPO_ROOT",
    "SHELLOPTS",
    "SSH_PORT_OVERRIDE",
    "VIRGL_OVERRIDE",
    "VNC_DISPLAY_OVERRIDE",
];

/// Bash variables that are integers, read-only or computed. Assigning one is not
/// a plain assignment: OPTIND=MEM=512 evaluates MEM=512 arithmetically and so
/// changes MEM, and UID=1 aborts the shell. Any BASH* or LC_* name is refused too.
const SHELL_SPECIAL: &[&str] = &[
    "COLUMNS",
    "COMP_WORDBREAKS",
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "HOSTNAME",
    "HOSTTYPE",
    "LANG",
    "LINENO",
    "LINES",
    "MACHTYPE",
    "MAILCHECK",
    "OLDPWD",
    "OPTARG",
    "OPTERR",
    "OPTIND",
    "OSTYPE",
    "PIPESTATUS",
    "POSIXLY_CORRECT",
    "PPID",
    "PROMPT_COMMAND",
    "PS1",
    "PS2",
    "PS3",
    "PWD",
    "RANDOM",
    "SECONDS",
    "SHELL",
    "SHLVL",
    "SRANDOM",
    "TMOUT",
    "UID",
];

/// A key instance.env must not set: the launcher's own variables and the shell's.
pub fn is_reserved(key: &str) -> bool {
    RESERVED_KEYS.contains(&key) || SHELL_SPECIAL.contains(&key) || key.starts_with("BASH") || key.starts_with("LC_")
}

/// Exported by run_instance.sh whatever their value.
const ALWAYS_EXPORTED: &[&str] = &[
    "ROOTFS_IMG",
    "DATA_IMG",
    "SD_IMG",
    "SSH_PORT",
    "VNC_DISPLAY",
    "KERNEL_IMG",
    "INITRD_IMG",
    "ARCH",
    "DEVICE",
    "DISPLAY_MODE",
];

/// Exported by run_instance.sh only when non-empty.
const EXPORTED_IF_SET: &[&str] = &["ENGINE_VNC_PORT", "SMP", "SCREEN", "GPU_MAX_OUTPUTS"];

pub const DISPLAY_MODES: &[&str] = &["sdl", "sdl-gl", "cocoa", "vnc", "egl-vnc", "none"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Virgl {
    On,
    Off,
}

/// Host ports for this launch, run_instance.sh's --ssh-port, --vnc-display and
/// --engine-vnc-port. Each wins over instance.env; None leaves the instance's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ports {
    pub ssh: Option<u16>,
    /// A display number, TCP port 5900 above it.
    pub vnc_display: Option<u16>,
    /// Only for an instance that records ENGINE_VNC_PORT.
    pub engine_vnc: Option<u16>,
}

/// Everything a launch depends on besides the host.
#[derive(Debug, Clone, Default)]
pub struct LaunchRequest {
    /// The checkout whose scripts/qemu will run, for BUILD_DIR's default.
    pub repo_root: PathBuf,
    /// The caller's environment. Only LAUNCH_KEYS and VIRGL are consulted.
    pub caller_env: BTreeMap<String, String>,
    /// --display.
    pub display: Option<String>,
    /// --gl / --no-gl.
    pub virgl: Option<Virgl>,
    /// Ask a QEMU that instance.env chooses what it can do, as the launcher
    /// will: for a start, which is about to run it.
    pub ask_instance_qemu: bool,
    /// Added to the caller's environment for a session.
    pub session_env: BTreeMap<String, String>,
    pub ports: Ports,
}

#[derive(Debug, Clone, Serialize)]
pub struct IgnoredKey {
    pub key: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub setting: &'static str,
    pub from: String,
    pub to: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileCheck {
    pub role: &'static str,
    pub path: Sourced<String>,
    pub exists: bool,
    pub size: Option<u64>,
}

/// The qcow2 a disk is attached from when LAYER_DIR is set.
#[derive(Debug, Clone, Serialize)]
pub struct Overlay {
    /// As in FileCheck: rootfs, data or sd.
    pub role: &'static str,
    /// QEMU's -drive id.
    pub drive_id: &'static str,
    pub path: String,
}

/// QEMU's -drive id for a disk's role, or "" for a role run_qemu.sh attaches no
/// drive for.
pub fn drive_id(role: &str) -> &'static str {
    match role {
        "rootfs" => "hd",
        "data" => "data",
        "sd" => "sd",
        _ => "",
    }
}

/// A raw image attached for this run beside the instance's disks, one entry of
/// EXTRA_DRIVES.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drive {
    /// The virtio serial the guest sees, qengine- and 12 hex digits.
    pub serial: String,
    pub read_only: bool,
    pub path: String,
    /// QEMU's -drive id, extra and its place in the list.
    pub drive_id: String,
    /// The qcow2 it is attached from when LAYER_DIR is set. A read-only one is
    /// attached from the image itself then too.
    pub overlay: Option<String>,
    pub size: Option<u64>,
}

/// EXTRA_DRIVES as run_qemu.sh takes it apart, or what it says of it.
fn parse_drives(value: &str, layer_dir: Option<&str>) -> std::result::Result<Vec<Drive>, String> {
    let mut out: Vec<Drive> = Vec::new();
    // Before it is split, as there: a tab or a newline ends no entry.
    if value.contains(|c: char| c.is_ascii_control()) {
        return Err(format!(
            "EXTRA_DRIVES must be plain SERIAL:MODE:PATH entries, got {value:?}"
        ));
    }
    for (i, entry) in split_words(value).into_iter().enumerate() {
        let mut parts = entry.splitn(3, ':');
        let (serial, mode, path) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        if !drive::is_serial(serial) {
            return Err(format!(
                "EXTRA_DRIVES serial '{serial}' is not qengine- and 12 hex digits"
            ));
        }
        if !matches!(mode, "rw" | "ro") {
            return Err(format!("EXTRA_DRIVES mode '{mode}' is not rw or ro"));
        }
        if !drive::path_ok(path) {
            return Err(format!(
                "EXTRA_DRIVES needs absolute paths without commas, spaces, quotes or wildcards, got '{path}'"
            ));
        }
        if out.iter().any(|d| d.serial == serial) {
            return Err(format!("EXTRA_DRIVES gives serial {serial} twice"));
        }
        let read_only = mode == "ro";
        out.push(Drive {
            serial: serial.into(),
            read_only,
            path: path.into(),
            drive_id: format!("extra{i}"),
            overlay: layer_dir
                .filter(|_| !read_only)
                .map(|d| format!("{d}/{}.qcow2", drive::role_of(serial))),
            size: std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len()),
        });
    }
    if out.len() > drive::MAX {
        return Err(format!(
            "EXTRA_DRIVES holds {} drives, and {} is the most",
            out.len(),
            drive::MAX
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct Forward {
    pub id: String,
    pub protocol: String,
    /// Empty means every interface, as QEMU reads `tcp::2225-:22`.
    pub host_address: String,
    pub host_port: u16,
    pub guest_port: u16,
    pub owner: &'static str,
    pub loopback: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listener {
    pub kind: &'static str,
    /// A TCP address ("" or "0.0.0.0" for every interface) or a unix socket path.
    pub address: String,
    pub port: Option<u16>,
    pub loopback: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct QemuPlan {
    pub binary: Option<Sourced<String>>,
    pub binary_exists: bool,
    pub machine: String,
    pub accel: Sourced<String>,
    pub cpu: Sourced<String>,
    pub mem: Sourced<String>,
    pub smp: Sourced<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayPlan {
    pub requested: Sourced<String>,
    pub mode: String,
    pub virgl: Sourced<String>,
    pub needs_gl: bool,
    /// Whether this QEMU serves GL for the mode; None when it was not probed.
    pub qemu_serves_gl: Option<bool>,
    pub changes: Vec<Change>,
    pub rendernode: Option<String>,
    pub screen: Sourced<String>,
    pub outputs: Sourced<u32>,
    pub gpu_device: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioPlan {
    pub card: Option<String>,
    pub backend: Sourced<String>,
    pub args: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LaunchPlan {
    /// The environment run_qemu.sh receives, restricted to the keys it reads.
    pub inputs: BTreeMap<String, Sourced<String>>,
    /// instance.env keys the launch will not see, and why.
    pub ignored: Vec<IgnoredKey>,
    pub device: Sourced<String>,
    pub arch: Sourced<String>,
    pub qemu: QemuPlan,
    pub display: DisplayPlan,
    /// The instance's own images, which are what the overlays lie on when
    /// layer_dir is set.
    pub disks: Vec<FileCheck>,
    pub layer_dir: Option<String>,
    /// One for each of `disks`, in its order. Empty without layer_dir.
    pub overlays: Vec<Overlay>,
    /// Attached for this run, after the instance's own.
    pub drives: Vec<Drive>,
    /// The VM state in the overlays that -loadvm resumes.
    pub loadvm: Option<String>,
    /// Whether the CPUs wait for a monitor's cont, -S.
    pub paused: bool,
    pub kernel: FileCheck,
    pub initrd: FileCheck,
    /// Read off the rootfs, which is what root=UUID= gets.
    pub root_uuid: Option<String>,
    pub forwards: Vec<Forward>,
    pub listeners: Vec<Listener>,
    /// What the guest may reach. Of a value the launcher refuses nothing is
    /// here, only a problem.
    pub network: Network,
    pub audio: AudioPlan,
    pub serial: Sourced<String>,
    pub snapshot: bool,
    pub kernel_cmdline: String,
    /// What run_qemu.sh will exec, given everything above. Empty when a problem
    /// stops the launch first, except for overlay_missing alone: a restore is
    /// planned and compared before its overlays are copied into place, and then
    /// this is what runs once they are.
    pub qemu_argv: Vec<String>,
    /// Values the request or the environment set over the instance's own.
    pub overrides: Vec<OverrideNote>,
    pub warnings: Vec<Note>,
    /// Each of these makes the launcher exit before or as QEMU starts.
    pub problems: Vec<Note>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverrideNote {
    pub key: String,
    pub value: String,
    pub instance_value: Option<String>,
    pub source: Source,
}

struct Shell<'a> {
    file: &'a EnvFile,
    env: BTreeMap<String, (String, Source)>,
}

impl Shell<'_> {
    /// The value after `. instance.env`.
    fn value(&self, key: &str) -> Option<(String, Source)> {
        if let Some(v) = self.file.get(key) {
            return Some((v.to_string(), Source::Instance));
        }
        self.env.get(key).cloned()
    }

    fn inherited(&self, key: &str) -> bool {
        self.env.contains_key(key)
    }
}

fn split_words(s: &str) -> Vec<String> {
    s.split_ascii_whitespace().map(str::to_string).collect()
}

/// Whether an ACCEL, options and all, runs `-cpu host`, which TCG refuses.
fn takes_host_cpu(accel: &str) -> bool {
    matches!(accel.split(',').next(), Some("kvm" | "hvf"))
}

fn port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u16>().ok().filter(|p| *p >= 1)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_loopback(addr: &str) -> bool {
    addr == "localhost" || addr.starts_with("127.") || addr == "::1"
}

/// A HOSTFWD entry, `tcp:127.0.0.1:8086-:80` or `udp:127.0.0.1:5000-10.0.2.15:5000`.
/// The same pattern run_qemu.sh checks.
pub fn parse_hostfwd(entry: &str) -> Option<Forward> {
    let (proto, rest) = entry.split_once(':')?;
    if proto != "tcp" && proto != "udp" {
        return None;
    }
    let (host, guest) = rest.split_once('-')?;
    let (haddr, hport) = host.rsplit_once(':')?;
    let (gaddr, gport) = guest.rsplit_once(':')?;
    let ipv4 = |a: &str| {
        a.is_empty() || {
            let parts: Vec<&str> = a.split('.').collect();
            parts.len() == 4
                && parts
                    .iter()
                    .all(|p| is_digits(p) && p.len() <= 3 && p.parse::<u16>().is_ok_and(|n| n < 256))
        }
    };
    if !ipv4(haddr) || !ipv4(gaddr) {
        return None;
    }
    Some(Forward {
        id: String::new(),
        protocol: proto.to_string(),
        host_address: haddr.to_string(),
        host_port: port(hport)?,
        guest_port: port(gport)?,
        owner: "session",
        loopback: is_loopback(haddr),
    })
}

/// A path QEMU will read inside a comma-separated option. QEMU escapes a comma as
/// two, which the launcher does not do, so one is refused here and there.
pub fn qemu_option_path_ok(p: &str) -> bool {
    p.starts_with('/') && !p.contains(',') && !p.chars().any(|c| c.is_whitespace())
}

/// macOS allows 104 bytes in sun_path, including the NUL; Linux 108.
pub const MAX_SOCKET_PATH: usize = 103;

/// The highest VNC display, 5900 below the highest TCP port.
const MAX_VNC_DISPLAY: u16 = u16::MAX - 5900;

/// One of e2fsprogs' tools, where run_qemu.sh looks for dumpe2fs: they are
/// routinely off PATH.
pub fn e2fs_tool(host: &dyn Host, name: &str) -> Option<PathBuf> {
    ["", "/sbin/", "/usr/sbin/", "/opt/homebrew/opt/e2fsprogs/sbin/"]
        .iter()
        .find_map(|dir| host.find_executable(&format!("{dir}{name}")))
}

pub fn resolve(file: &EnvFile, req: &LaunchRequest, host: &dyn Host) -> LaunchPlan {
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    let mut overrides = Vec::new();

    // The caller's environment, with a session's additions over it.
    let mut env: BTreeMap<String, (String, Source)> = BTreeMap::new();
    for (k, v) in &req.caller_env {
        if LAUNCH_KEYS.contains(&k.as_str()) || k == "VIRGL" || LEGACY_KEYS.contains(&k.as_str()) {
            env.insert(k.clone(), (v.clone(), Source::Environment));
        }
    }
    for (k, v) in &req.session_env {
        env.insert(k.clone(), (v.clone(), Source::Session));
        if file.assigns(k) {
            problems.push(note(
                "session_key_in_instance",
                format!("instance.env sets {k}, which a session sets itself; remove it from instance.env"),
            ));
        }
    }
    let shell = Shell { file, env };

    for key in file.keys().into_iter().filter(|k| is_reserved(k)) {
        {
            problems.push(note(
                "reserved_key",
                format!("instance.env sets {key}, which changes how the launcher itself runs"),
            ));
        }
    }

    // run_instance.sh: --display, then the legacy LAUNCHER mapping, then sdl.
    let mut display_requested = match shell.value("DISPLAY_MODE") {
        Some((v, s)) if !v.is_empty() => Some(sourced(v, s)),
        _ => None,
    };
    if let Some(d) = &req.display {
        if let Some(prev) = &display_requested {
            overrides.push(OverrideNote {
                key: "DISPLAY_MODE".into(),
                value: d.clone(),
                instance_value: Some(prev.value.clone()),
                source: Source::Override,
            });
        }
        display_requested = Some(sourced(d.clone(), Source::Override));
    }
    if display_requested.is_none()
        && let Some((launcher, _)) = shell.value("LAUNCHER").filter(|(v, _)| !v.is_empty())
    {
        let mode = if launcher.ends_with("_virgl.sh") {
            "sdl-gl"
        } else if launcher.ends_with("_vnc.sh") {
            "vnc"
        } else if launcher.ends_with("_macos.sh") {
            "cocoa"
        } else {
            "sdl"
        };
        warnings.push(note(
            "legacy_launcher_key",
            format!(
                "instance.env records LAUNCHER={launcher}, which predates DISPLAY_MODE; the launcher maps it to {mode}"
            ),
        ));
        display_requested = Some(sourced(mode.to_string(), Source::Legacy));
    }
    let display_requested = display_requested.unwrap_or_else(|| sourced("sdl".to_string(), Source::Default));

    // run_instance.sh refuses to start without both disks.
    let shell_rootfs = shell.value("ROOTFS_IMG").filter(|(v, _)| !v.is_empty());
    let shell_data = shell.value("DATA_IMG").filter(|(v, _)| !v.is_empty());

    // run_instance.sh: the port flags, over what instance.env says. Without the
    // instance's own ENGINE_VNC_PORT its flag is refused: that key marks a legacy
    // instance and also decides the sound card.
    let mut port_flags: BTreeMap<&str, String> = BTreeMap::new();
    if let Some(p) = req.ports.ssh {
        port_flags.insert("SSH_PORT", p.to_string());
    }
    if let Some(n) = req.ports.vnc_display {
        port_flags.insert("VNC_DISPLAY", n.to_string());
        // The launcher checks its flag whatever the display mode, and the mode
        // only decides below whether anything listens there.
        if n > MAX_VNC_DISPLAY {
            problems.push(note(
                "invalid_vnc_display",
                format!("--vnc-display must be a number from 0 to {MAX_VNC_DISPLAY}, got '{n}'"),
            ));
        }
    }
    if let Some(p) = req.ports.engine_vnc {
        if file.get("ENGINE_VNC_PORT").is_some_and(|v| !v.is_empty()) {
            port_flags.insert("ENGINE_VNC_PORT", p.to_string());
        } else {
            problems.push(note(
                "engine_vnc_port_unset",
                "--engine-vnc-port needs ENGINE_VNC_PORT in instance.env; the instance has no Engine VNC server",
            ));
        }
    }
    for (key, value) in &port_flags {
        overrides.push(OverrideNote {
            key: key.to_string(),
            value: value.clone(),
            instance_value: file.get(key).filter(|v| !v.is_empty()).map(str::to_string),
            source: Source::Override,
        });
    }

    // What reaches run_qemu.sh.
    let mut inputs: BTreeMap<String, Sourced<String>> = BTreeMap::new();
    let mut ignored = Vec::new();
    for key in LAUNCH_KEYS.iter().chain(["VIRGL"].iter()) {
        let key = *key;
        if key == "DISPLAY_MODE" {
            inputs.insert(key.into(), display_requested.clone());
            continue;
        }
        if key == "VIRGL"
            && let Some(v) = req.virgl
        {
            let value = if v == Virgl::On { "on" } else { "off" };
            inputs.insert(key.into(), sourced(value.into(), Source::Override));
            continue;
        }
        if let Some(value) = port_flags.get(key) {
            inputs.insert(key.into(), sourced(value.clone(), Source::Override));
            continue;
        }
        let Some((value, source)) = shell.value(key) else {
            continue;
        };
        let exported = ALWAYS_EXPORTED.contains(&key)
            || (EXPORTED_IF_SET.contains(&key) && !value.is_empty())
            || file.exports(key)
            || shell.inherited(key);
        if exported {
            if source == Source::Instance
                && let Some((env_value, env_source)) = shell.env.get(key)
                && env_value != &value
            {
                // The file is sourced over the environment, so its value wins.
                warnings.push(note(
                    "environment_shadowed",
                    format!(
                        "{key}={env_value} from the {} is replaced by instance.env's {key}={value}",
                        if *env_source == Source::Session {
                            "session"
                        } else {
                            "environment"
                        }
                    ),
                ));
            }
            inputs.insert(key.into(), sourced(value, source));
        } else if source == Source::Instance {
            ignored.push(IgnoredKey {
                key: key.into(),
                reason: "not_exported",
            });
        }
    }
    for key in file.keys() {
        let known = LAUNCH_KEYS.contains(&key)
            || key == "VIRGL"
            || is_record_key(key)
            || LEGACY_KEYS.contains(&key)
            || is_reserved(key)
            || SESSION_KEYS.contains(&key);
        if !known {
            ignored.push(IgnoredKey {
                key: key.to_string(),
                reason: "unknown_key",
            });
        } else if is_record_key(key) {
            ignored.push(IgnoredKey {
                key: key.to_string(),
                reason: "build_record",
            });
        }
    }
    for key in [
        "SSH_PORT",
        "VNC_DISPLAY",
        "ENGINE_VNC_PORT",
        "SMP",
        "SCREEN",
        "GPU_MAX_OUTPUTS",
        "MEM",
        "ACCEL",
        "CPU",
    ] {
        if let Some(v) = inputs.get(key)
            && v.source == Source::Environment
            && !file.assigns(key)
        {
            overrides.push(OverrideNote {
                key: key.into(),
                value: v.value.clone(),
                instance_value: None,
                source: Source::Environment,
            });
        }
    }

    let input = |k: &str| inputs.get(k).filter(|v| !v.value.is_empty()).cloned();
    let raw = |k: &str| inputs.get(k).map(|v| v.value.clone()).unwrap_or_default();

    // run_qemu.sh from here.
    let build_dir_input = input("BUILD_DIR");
    let build_dir = build_dir_input
        .as_ref()
        .map(|v| v.value.clone())
        .unwrap_or_else(|| req.repo_root.join("build").display().to_string());
    let device = input("DEVICE").unwrap_or_else(|| sourced("engine".into(), Source::Default));
    let arch = input("ARCH").unwrap_or_else(|| sourced("arm64".into(), Source::Default));
    let (dev, ar) = (device.value.as_str(), arch.value.as_str());

    let screen = match input("SCREEN") {
        Some(s) => s,
        None => {
            let v = match (dev, ar) {
                ("mpc-sample", _) => "320x240",
                ("headrush", "arm64") => "160x128",
                _ => "1280x800",
            };
            sourced(v.to_string(), Source::Default)
        }
    };
    let (screen_w, screen_h) = match screen.value.split_once('x') {
        Some((w, h)) => (w.to_string(), h.to_string()),
        None => (screen.value.clone(), screen.value.clone()),
    };
    if !screen
        .value
        .split_once('x')
        .is_some_and(|(w, h)| is_digits(w) && is_digits(h))
    {
        problems.push(note(
            "invalid_screen",
            format!("SCREEN={} is not WIDTHxHEIGHT", screen.value),
        ));
    }

    // arch_devices.sh: the QEMU binary.
    let qemu_bin = match input("QEMU_BIN") {
        Some(b) => Some(b),
        None => {
            let mut candidates = vec![
                format!("{build_dir}/qemu-virgl/prefix/bin/qemu-system-aarch64"),
                "qemu-system-aarch64".to_string(),
                "/opt/homebrew/bin/qemu-system-aarch64".to_string(),
                "/usr/local/bin/qemu-system-aarch64".to_string(),
            ];
            if ar == "armhf" {
                candidates.push("qemu-system-arm".into());
                candidates.push("/opt/homebrew/bin/qemu-system-arm".into());
            }
            // QEMU_BIN becomes the candidate as written, a bare name included,
            // which exec then looks up on PATH again.
            candidates
                .into_iter()
                .find(|c| host.find_executable(c).is_some())
                .map(|b| sourced(b, Source::Derived))
        }
    };
    if qemu_bin.is_none() {
        problems.push(note(
            "qemu_not_found",
            format!("no QEMU binary found for {ar}; install qemu-system-aarch64 or set QEMU_BIN"),
        ));
    }
    let qemu_path = qemu_bin.as_ref().and_then(|b| host.find_executable(&b.value));
    let binary_exists = qemu_path.is_some();
    if let Some(bin) = &qemu_bin
        && !binary_exists
    {
        problems.push(note(
            "qemu_not_executable",
            format!("QEMU_BIN {} is not an executable file", bin.value),
        ));
    }
    // Inspection runs QEMU's help queries, so it runs only a binary the caller
    // chose or the launcher's own search found. One named by instance.env, or
    // found under a BUILD_DIR it names, is the file's to choose and inspection
    // will not execute it: its answers are reported as unprobed.
    let virgl_candidate = format!("{build_dir}/qemu-virgl/prefix/bin/qemu-system-aarch64");
    let chosen_by_file = !req.ask_instance_qemu
        && qemu_bin.as_ref().is_some_and(|b| {
            b.source == Source::Instance
                || (b.value == virgl_candidate
                    && build_dir_input.as_ref().is_some_and(|d| d.source == Source::Instance))
        });
    if chosen_by_file && host.probes_qemu() {
        warnings.push(note(
            "qemu_unprobed",
            "instance.env chooses the QEMU binary, which inspection does not run; GL and audio support are unprobed",
        ));
    }
    let trusted_qemu = qemu_path.as_deref().filter(|_| !chosen_by_file);
    let help = |args: &[&str]| -> Option<String> { trusted_qemu.and_then(|p| host.qemu_help(p, args)) };
    let probed = host.probes_qemu() && trusted_qemu.is_some();

    // arch_devices.sh's _kvm_ok.
    let kvm_ok = |warnings: &mut Vec<Note>| {
        host.os() == "Linux"
            && host.kvm_accessible()
            && match help(&["-accel", "help"]) {
                Some(h) => h.split_whitespace().any(|w| w == "kvm"),
                // A binary that cannot answer fails the script's grep.
                None if probed => false,
                None => {
                    warnings.push(note(
                        "accel_unprobed",
                        "QEMU was not asked whether it can use KVM; assuming /dev/kvm decides",
                    ));
                    true
                }
            }
    };
    let arm64_linux = host.os() == "Linux" && matches!(host.machine(), "aarch64" | "arm64");
    // And its _say_tcg.
    let say_tcg = |warnings: &mut Vec<Note>| {
        if arm64_linux {
            warnings.push(note(
                "kvm_unavailable",
                "KVM is not available to this QEMU or this user, so the guest runs under TCG, many times slower",
            ));
        }
    };

    let mut mem = input("MEM");
    let mut smp = input("SMP");
    let mut accel = input("ACCEL");
    let mut cpu = input("CPU");
    let machine;
    let arch_cpu_default;
    let mut arch_kernel_args = String::new();
    match ar {
        "arm64" => {
            machine = "virt,highmem=on";
            arch_cpu_default = "max";
        }
        "armhf" => {
            machine = "virt,highmem=off";
            arch_cpu_default = "cortex-a15";
            arch_kernel_args = "virtio_snd.pcm_periods_max=128".into();
            let m = mem.get_or_insert_with(|| sourced("2048".into(), Source::Default));
            if is_digits(&m.value) && m.value.parse::<u64>().unwrap_or(u64::MAX) > 3072 {
                problems.push(note(
                    "mem_too_large",
                    format!(
                        "MEM={} exceeds the 3072 a 32-bit guest has under virt,highmem=off",
                        m.value
                    ),
                ));
            }
            smp.get_or_insert_with(|| sourced("4".into(), Source::Default));
            let kvm_ok = kvm_ok(&mut warnings);
            let accel = accel.get_or_insert_with(|| {
                if !kvm_ok {
                    say_tcg(&mut warnings);
                }
                let a = if kvm_ok { "kvm" } else { "tcg" };
                sourced(a.into(), Source::Derived)
            });
            if kvm_ok && takes_host_cpu(&accel.value) {
                let aarch64 = qemu_bin
                    .as_ref()
                    .is_some_and(|b| b.value.rsplit('/').next().unwrap_or("").contains("aarch64"));
                cpu.get_or_insert_with(|| {
                    sourced(
                        if aarch64 { "host,aarch64=off" } else { "host" }.into(),
                        Source::Derived,
                    )
                });
            } else {
                cpu.get_or_insert_with(|| sourced("cortex-a15".into(), Source::Derived));
            }
        }
        other => {
            machine = "";
            arch_cpu_default = "max";
            problems.push(note(
                "unsupported_arch",
                format!("ARCH={other}; expected arm64 or armhf"),
            ));
        }
    }

    // GPU and per-head tablets.
    let outputs_raw = input("GPU_MAX_OUTPUTS").unwrap_or_else(|| sourced("1".into(), Source::Default));
    // QEMU's virtio-gpu takes at most 16 heads; the launcher would build a
    // tablet per head first, however many that is.
    let outputs: u32 = if is_digits(&outputs_raw.value) {
        match outputs_raw.value.parse::<u32>() {
            Ok(n) if n <= 16 => n,
            _ => {
                problems.push(note(
                    "invalid_gpu_outputs",
                    format!(
                        "GPU_MAX_OUTPUTS={} is above the 16 heads virtio-gpu offers",
                        outputs_raw.value
                    ),
                ));
                1
            }
        }
    } else {
        problems.push(note(
            "invalid_gpu_outputs",
            format!(
                "GPU_MAX_OUTPUTS must be a positive integer, got '{}'",
                outputs_raw.value
            ),
        ));
        1
    };
    let mut gpu_dev = format!("virtio-gpu-pci,edid=off,xres={screen_w},yres={screen_h}");
    let mut gpu_gl_dev = format!("virtio-gpu-gl-pci,edid=off,xres={screen_w},yres={screen_h}");
    let mut input_devs = split_words("-device usb-ehci -device qemu-xhci,id=xhci -device usb-kbd -device usb-tablet");
    if outputs > 1 {
        gpu_dev.push_str(&format!(",id=qengine-gpu,max_outputs={outputs}"));
        gpu_gl_dev.push_str(&format!(",id=qengine-gpu,max_outputs={outputs}"));
        input_devs.truncate(input_devs.len() - 2);
        for head in 0..outputs {
            input_devs.push("-device".into());
            input_devs.push(format!("usb-tablet,display=qengine-gpu,head={head}"));
        }
    }
    let outputs = sourced(outputs, outputs_raw.source);

    // display_modes.sh.
    let virgl = input("VIRGL").unwrap_or_else(|| sourced("auto".into(), Source::Default));
    if !matches!(virgl.value.as_str(), "auto" | "on" | "off") {
        problems.push(note(
            "invalid_virgl",
            format!("VIRGL must be auto, on or off (got '{}')", virgl.value),
        ));
    }
    let rendernode = match host.os() {
        "Darwin" => input("RENDERNODE").map(|v| v.value),
        _ => Some(
            input("RENDERNODE")
                .map(|v| v.value)
                .unwrap_or_else(|| "/dev/dri/renderD128".into()),
        ),
    };
    let listen = input("LISTEN_ADDR").map(|v| v.value).unwrap_or_default();
    if !listen.is_empty() && parse_hostfwd(&format!("tcp:{listen}:1-:1")).is_none() {
        problems.push(note(
            "invalid_listen_addr",
            format!("LISTEN_ADDR must be an IPv4 address, got '{listen}'"),
        ));
    }
    let vnc_display = input("VNC_DISPLAY").map(|v| v.value).unwrap_or_else(|| "1".into());
    struct Mode {
        args: Vec<String>,
        needs_gl: bool,
        gl_mode: Option<&'static str>,
        nogl_mode: &'static str,
        gl_backend: Option<&'static str>,
    }
    let resolve_mode = |mode: &str| -> Option<Mode> {
        let vnc = format!("{listen}:{vnc_display}");
        Some(match mode {
            "sdl" => Mode {
                args: split_words("-display sdl,show-cursor=on"),
                needs_gl: false,
                gl_mode: Some("sdl-gl"),
                nogl_mode: "sdl",
                gl_backend: None,
            },
            "sdl-gl" => Mode {
                args: split_words("-display sdl,gl=on,show-cursor=on"),
                needs_gl: true,
                gl_mode: Some("sdl-gl"),
                nogl_mode: "sdl",
                gl_backend: Some("sdl"),
            },
            "cocoa" => Mode {
                args: split_words("-display cocoa,show-cursor=on"),
                needs_gl: false,
                gl_mode: Some("egl-vnc"),
                nogl_mode: "cocoa",
                gl_backend: None,
            },
            "vnc" => Mode {
                args: vec!["-vnc".into(), vnc],
                needs_gl: false,
                gl_mode: Some("egl-vnc"),
                nogl_mode: "vnc",
                gl_backend: None,
            },
            "egl-vnc" => {
                let egl = match &rendernode {
                    Some(r) if !r.is_empty() => format!("egl-headless,rendernode={r}"),
                    _ => "egl-headless".to_string(),
                };
                Mode {
                    args: vec!["-display".into(), egl, "-vnc".into(), vnc],
                    needs_gl: true,
                    gl_mode: Some("egl-vnc"),
                    nogl_mode: "vnc",
                    gl_backend: Some("egl-headless"),
                }
            }
            "none" => Mode {
                args: split_words("-display none"),
                needs_gl: false,
                gl_mode: None,
                nogl_mode: "none",
                gl_backend: None,
            },
            _ => return None,
        })
    };
    let mut mode_name = display_requested.value.clone();
    let mut changes = Vec::new();
    let mut qemu_serves_gl = None;
    let mut mode = resolve_mode(&mode_name);
    match &mode {
        None => problems.push(note(
            "unknown_display_mode",
            format!(
                "unknown DISPLAY_MODE '{mode_name}'; known modes: {}",
                DISPLAY_MODES.join(" ")
            ),
        )),
        Some(m) if virgl.value == "off" && m.needs_gl => {
            changes.push(Change {
                setting: "display",
                from: mode_name.clone(),
                to: m.nogl_mode.into(),
                reason: "VIRGL=off".into(),
            });
            mode_name = m.nogl_mode.into();
        }
        Some(m) if virgl.value == "on" && !m.needs_gl => match m.gl_mode {
            Some(gl) => {
                changes.push(Change {
                    setting: "display",
                    from: mode_name.clone(),
                    to: gl.into(),
                    reason: "VIRGL=on".into(),
                });
                mode_name = gl.into();
            }
            None => warnings.push(note(
                "no_gl_variant",
                format!("VIRGL=on, but DISPLAY_MODE={mode_name} has no GL variant"),
            )),
        },
        Some(_) => {}
    }
    if mode.is_some() {
        mode = resolve_mode(&mode_name);
    }
    let gl_check = mode
        .as_ref()
        .filter(|m| m.needs_gl)
        .map(|m| (m.gl_backend.unwrap_or(""), m.nogl_mode));
    if let Some((backend, nogl)) = gl_check
        && qemu_path.is_some()
    {
        let fallback = match (help(&["-device", "help"]), help(&["-display", "help"])) {
            (Some(dev_help), Some(dpy_help)) => {
                let serves = dev_help.contains("virtio-gpu-gl-pci") && dpy_help.contains(backend);
                qemu_serves_gl = Some(serves);
                (!serves).then(|| format!("this QEMU cannot serve virgl with {backend}; the guest renders on its CPU"))
            }
            // The script reads a binary that cannot answer as one without GL.
            _ if probed => {
                qemu_serves_gl = Some(false);
                Some("QEMU did not answer -device help".to_string())
            }
            _ => {
                warnings.push(note(
                    "gl_unprobed",
                    format!("{mode_name} needs virgl; whether this QEMU serves it was not probed, so the launcher may fall back to {nogl}"),
                ));
                None
            }
        };
        if let Some(reason) = fallback {
            changes.push(Change {
                setting: "display",
                from: mode_name.clone(),
                to: nogl.into(),
                reason,
            });
            mode_name = nogl.into();
            mode = resolve_mode(&mode_name);
        }
    }
    let (display_args, needs_gl) = mode.as_ref().map(|m| (m.args.clone(), m.needs_gl)).unwrap_or_default();
    let gpu = if needs_gl { gpu_gl_dev } else { gpu_dev };

    let (audio_backend, audio_id) = match host.os() {
        "Darwin" => (
            input("AUDIODEV_BACKEND")
                .unwrap_or_else(|| sourced("coreaudio,out.frequency=48000".into(), Source::Default)),
            "mac",
        ),
        _ => (
            input("AUDIODEV_BACKEND").unwrap_or_else(|| sourced("pipewire,timer-period=20000".into(), Source::Default)),
            "host",
        ),
    };

    // Kernel, initrd and disks.
    let (kern, init) = match ar {
        "armhf" => ("vmlinuz-generic-armhf", "initrd-generic-armhf"),
        _ => ("vmlinuz-generic-arm64", "initrd-generic-arm64"),
    };
    let data_default = match (dev, ar) {
        ("engine", _) => Some("data_disk.img"),
        ("mpc" | "mpc-sample" | "headrush", "arm64") => Some("data_disk.img"),
        ("mpc", _) | ("drummodule", _) | ("headrush", _) => Some("emmc.img"),
        _ => None,
    };
    if data_default.is_none() {
        problems.push(note(
            "unknown_device",
            format!("unknown DEVICE '{dev}' (expected engine, mpc, mpc-sample, drummodule or headrush)"),
        ));
    }
    let file_check = |role: &'static str, value: Sourced<String>| -> FileCheck {
        let meta = std::fs::metadata(&value.value).ok();
        FileCheck {
            role,
            exists: meta.is_some(),
            size: meta.map(|m| m.len()),
            path: value,
        }
    };
    let rootfs = input("ROOTFS_IMG").unwrap_or_else(|| sourced(format!("{build_dir}/rootfs_out.img"), Source::Default));
    let data = input("DATA_IMG").unwrap_or_else(|| {
        sourced(
            format!("{build_dir}/{}", data_default.unwrap_or("data_disk.img")),
            Source::Default,
        )
    });
    let sd = input("SD_IMG");
    let kernel = file_check(
        "kernel",
        input("KERNEL_IMG").unwrap_or_else(|| sourced(format!("{build_dir}/{kern}"), Source::Default)),
    );
    let initrd = file_check(
        "initrd",
        input("INITRD_IMG").unwrap_or_else(|| sourced(format!("{build_dir}/{init}"), Source::Default)),
    );
    let mut disks = vec![file_check("rootfs", rootfs.clone()), file_check("data", data.clone())];
    if let Some(sd) = &sd {
        disks.push(file_check("sd", sd.clone()));
    }
    if shell_rootfs.is_none() {
        problems.push(note(
            "rootfs_unset",
            "ROOTFS_IMG is not set, and run_instance.sh requires it",
        ));
    }
    if shell_data.is_none() {
        problems.push(note(
            "data_unset",
            "DATA_IMG is not set, and run_instance.sh requires it",
        ));
    }
    for d in &disks {
        if d.size.unwrap_or(0) == 0 {
            problems.push(note(
                "image_missing",
                format!("required image missing or empty: {}", d.path.value),
            ));
        }
    }
    for f in [&kernel, &initrd] {
        if !f.exists {
            problems.push(note(
                "kernel_missing",
                format!(
                    "{} not found: {}; build it with scripts/build_scripts/get_kernel.sh --arch {ar}",
                    f.role, f.path.value
                ),
            ));
        }
    }

    let mem = mem.unwrap_or_else(|| sourced("4096".into(), Source::Default));
    let smp = smp.unwrap_or_else(|| sourced("8".into(), Source::Default));
    let ssh_port = input("SSH_PORT").unwrap_or_else(|| sourced("2225".into(), Source::Default));
    let serial_socket = input("SERIAL_SOCKET").map(|v| v.value);
    let serial = match &serial_socket {
        Some(_) => sourced("chardev:serial0".to_string(), Source::Session),
        None => input("SERIAL").unwrap_or_else(|| sourced("mon:stdio".into(), Source::Default)),
    };

    if e2fs_tool(host, "dumpe2fs").is_none() {
        problems.push(note(
            "dumpe2fs_missing",
            "dumpe2fs not found, and run_qemu.sh reads the root UUID with it (install e2fsprogs)",
        ));
    }
    let root_uuid = ext4::read_superblock(Path::new(&rootfs.value)).map(|s| s.uuid);
    if root_uuid.is_none() && disks[0].exists {
        problems.push(note(
            "root_uuid_unreadable",
            format!("could not read a filesystem UUID from {}", rootfs.value),
        ));
    }
    if let (Some(img), Some(rec)) = (&root_uuid, file.get("ROOT_UUID"))
        && !rec.is_empty()
        && rec != img
    {
        warnings.push(note(
            "root_uuid_stale",
            format!("instance.env records ROOT_UUID={rec}, the rootfs has {img}; the launcher uses the rootfs"),
        ));
    }

    let (accel, cpu) = {
        let c = match (host.os(), host.machine()) {
            ("Darwin", "arm64") => "host",
            _ if arm64_linux => "host",
            _ => arch_cpu_default,
        };
        let accel = accel.unwrap_or_else(|| {
            let a = match (host.os(), host.machine()) {
                ("Darwin", "arm64") => "hvf",
                _ if arm64_linux && kvm_ok(&mut warnings) => "kvm",
                _ => {
                    say_tcg(&mut warnings);
                    "tcg"
                }
            };
            sourced(a.into(), Source::Derived)
        });
        let c = if takes_host_cpu(&accel.value) {
            c
        } else {
            arch_cpu_default
        };
        (accel, cpu.unwrap_or_else(|| sourced(c.into(), Source::Derived)))
    };

    // Network.
    let mut network = Network::default();
    let guest_network = raw("GUEST_NETWORK");
    match guest_network.as_str() {
        "" => {}
        "isolated" => network.mode = NetworkMode::Isolated,
        other => problems.push(note(
            "invalid_guest_network",
            format!("GUEST_NETWORK must be isolated or unset, got '{other}'"),
        )),
    }
    let mut guestfwd = String::new();
    match network::parse_env_services(&raw("HOST_SERVICES")) {
        Ok(services) => {
            let helper = raw("HOST_SERVICE_HELPER");
            if !services.is_empty() && !network::helper_path_ok(&helper) {
                problems.push(note(
                    "invalid_host_service",
                    format!(
                        "HOST_SERVICES needs HOST_SERVICE_HELPER, an absolute path of letters, digits, '/', '.', '_' and '-', got '{helper}'"
                    ),
                ));
            }
            for s in &services {
                guestfwd.push_str(&format!(
                    ",guestfwd=tcp:{}-cmd:{helper} {} {} {}",
                    s.guest,
                    network::HELPER_COMMAND,
                    s.host_address,
                    s.host_port
                ));
            }
            network.host_services = services;
        }
        Err(message) => problems.push(note("invalid_host_service", message)),
    }
    let isolated = network.mode == NetworkMode::Isolated;
    let mut forwards = Vec::new();
    let mut listeners = Vec::new();
    let mut netdev = format!(
        "user,id=net0{},hostfwd=tcp:{listen}:{}-:22",
        if isolated { network::RESTRICT } else { "" },
        ssh_port.value
    );
    match port(&ssh_port.value) {
        Some(p) => forwards.push(Forward {
            id: "ssh".into(),
            protocol: "tcp".into(),
            host_address: listen.clone(),
            host_port: p,
            guest_port: 22,
            owner: "launcher",
            loopback: is_loopback(&listen),
        }),
        None => problems.push(note(
            "invalid_port",
            format!("SSH_PORT must be a TCP port, got '{}'", ssh_port.value),
        )),
    }
    let engine_vnc = input("ENGINE_VNC_PORT");
    if let Some(evp) = &engine_vnc {
        match port(&evp.value) {
            Some(p) => {
                netdev.push_str(&format!(",hostfwd=tcp:127.0.0.1:{}-:5900", evp.value));
                forwards.push(Forward {
                    id: "engine-vnc".into(),
                    protocol: "tcp".into(),
                    host_address: "127.0.0.1".into(),
                    host_port: p,
                    guest_port: 5900,
                    owner: "launcher",
                    loopback: true,
                });
            }
            None => problems.push(note(
                "invalid_port",
                format!(
                    "ENGINE_VNC_PORT must be a TCP port between 1 and 65535, got '{}'",
                    evp.value
                ),
            )),
        }
    }
    if let Some(h) = input("HOSTFWD") {
        for (i, entry) in h.value.split_ascii_whitespace().enumerate() {
            match parse_hostfwd(entry) {
                Some(f) if isolated && f.protocol == "udp" => problems.push(note(
                    "udp_forward_isolated",
                    format!("HOSTFWD entry '{entry}' is udp, which an isolated guest cannot answer"),
                )),
                Some(mut f) => {
                    netdev.push_str(&format!(",hostfwd={entry}"));
                    f.id = format!("fwd{}", i + 1);
                    forwards.push(f);
                }
                None => problems.push(note(
                    "invalid_hostfwd",
                    format!("HOSTFWD entry '{entry}' is not proto:addr:port-addr:port"),
                )),
            }
        }
    }
    netdev.push_str(&guestfwd);
    for f in &forwards {
        let kind = match f.id.as_str() {
            "ssh" => "ssh",
            "engine-vnc" => "engine_vnc",
            _ => "forward",
        };
        listeners.push(Listener {
            kind,
            address: f.host_address.clone(),
            port: Some(f.host_port),
            loopback: f.loopback,
        });
    }
    if matches!(mode_name.as_str(), "vnc" | "egl-vnc") {
        match vnc_display.parse::<u16>().ok().and_then(|n| n.checked_add(5900)) {
            Some(p) if is_digits(&vnc_display) => listeners.push(Listener {
                kind: "qemu_vnc",
                address: listen.clone(),
                port: Some(p),
                loopback: is_loopback(&listen),
            }),
            // Said above for the flag.
            _ if req.ports.vnc_display.is_some() => {}
            _ => problems.push(note(
                "invalid_vnc_display",
                format!("VNC_DISPLAY must be a display number, got '{vnc_display}'"),
            )),
        }
    }

    for l in listeners.iter().filter(|l| !l.loopback) {
        warnings.push(note(
            "public_listener",
            format!(
                "{} listens on every interface at port {}; other machines on the network can reach it",
                l.kind,
                l.port.unwrap_or(0)
            ),
        ));
    }

    // Session additions to run_qemu.sh.
    let mut session_args = Vec::new();
    if let Some(q) = input("QMP_SOCKET") {
        if !qemu_option_path_ok(&q.value) || q.value.len() > MAX_SOCKET_PATH {
            problems.push(note(
                "invalid_socket_path",
                format!(
                    "QMP_SOCKET must be an absolute path under {MAX_SOCKET_PATH} bytes without commas or spaces: {}",
                    q.value
                ),
            ));
        }
        session_args.push("-qmp".to_string());
        session_args.push(format!("unix:{},server=on,wait=off", q.value));
        listeners.push(Listener {
            kind: "qmp",
            address: q.value.clone(),
            port: None,
            loopback: true,
        });
    }
    if let Some(q) = input("QMP_EVENT_SOCKET") {
        if !qemu_option_path_ok(&q.value) || q.value.len() > MAX_SOCKET_PATH {
            problems.push(note(
                "invalid_socket_path",
                format!(
                    "QMP_EVENT_SOCKET must be an absolute path under {MAX_SOCKET_PATH} bytes without commas or spaces: {}",
                    q.value
                ),
            ));
        }
        session_args.push("-qmp".to_string());
        session_args.push(format!("unix:{},server=on,wait=off", q.value));
        listeners.push(Listener {
            kind: "qmp_events",
            address: q.value.clone(),
            port: None,
            loopback: true,
        });
    }
    if let Some(s) = &serial_socket {
        let log = input("SERIAL_LOG").map(|v| v.value);
        for p in std::iter::once(s).chain(log.iter()) {
            if !qemu_option_path_ok(p) {
                problems.push(note(
                    "invalid_socket_path",
                    format!("serial paths must be absolute without commas or spaces: {p}"),
                ));
            }
        }
        if s.len() > MAX_SOCKET_PATH {
            problems.push(note(
                "invalid_socket_path",
                format!("SERIAL_SOCKET is over {MAX_SOCKET_PATH} bytes: {s}"),
            ));
        }
        let mut chardev = format!("socket,id=serial0,path={s},server=on,wait=off");
        if let Some(l) = &log {
            chardev.push_str(&format!(",logfile={l},logappend=on"));
        }
        session_args.push("-chardev".into());
        session_args.push(chardev);
        listeners.push(Listener {
            kind: "serial",
            address: s.clone(),
            port: None,
            loopback: true,
        });
    }
    let snapshot = input("SNAPSHOT").is_some_and(|v| v.value == "1");
    if snapshot {
        session_args.push("-snapshot".into());
    }
    let layer_dir = input("LAYER_DIR").map(|v| v.value);
    let drives = parse_drives(&raw("EXTRA_DRIVES"), layer_dir.as_deref()).unwrap_or_else(|why| {
        problems.push(note("invalid_drives", why));
        Vec::new()
    });
    for d in drives.iter().filter(|d| d.size.is_none()) {
        problems.push(note("drive_missing", format!("no image file at {}", d.path)));
    }
    let mut overlays = Vec::new();
    if let Some(dir) = &layer_dir {
        for d in &disks {
            overlays.push(Overlay {
                role: d.role,
                drive_id: drive_id(d.role),
                path: format!("{dir}/{}.qcow2", d.role),
            });
        }
        if !qemu_option_path_ok(dir) {
            problems.push(note(
                "invalid_layer_dir",
                format!("LAYER_DIR must be an absolute path without commas or spaces: {dir}"),
            ));
        } else if snapshot {
            problems.push(note(
                "layer_with_snapshot",
                "LAYER_DIR and SNAPSHOT=1 exclude each other: one keeps what the guest writes, the other drops it",
            ));
        } else {
            let of_drives = drives
                .iter()
                .filter_map(|d| Some((drive::role_of(&d.serial), d.overlay.clone()?)));
            for (role, path) in overlays
                .iter()
                .map(|o| (o.role.to_string(), o.path.clone()))
                .chain(of_drives)
            {
                if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
                    problems.push(note(
                        "overlay_missing",
                        format!("LAYER_DIR has no overlay for the {role} disk, or an empty one: {path}"),
                    ));
                }
            }
        }
    }
    let loadvm = input("LOADVM").map(|v| v.value);
    if let Some(tag) = &loadvm {
        if tag.len() > 64 || !tag.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            problems.push(note(
                "invalid_loadvm",
                format!("LOADVM must be 1 to 64 letters, digits, '.', '_' or '-', got '{tag}'"),
            ));
        } else if layer_dir.is_none() {
            problems.push(note(
                "loadvm_without_layer",
                "LOADVM needs LAYER_DIR; only an overlay holds a VM's state",
            ));
        }
        session_args.push("-loadvm".into());
        session_args.push(tag.clone());
    }
    let start_paused = raw("START_PAUSED");
    let paused = start_paused == "1";
    if paused {
        session_args.push("-S".into());
    } else if !start_paused.is_empty() {
        problems.push(note(
            "invalid_start_paused",
            format!("START_PAUSED must be 1 or unset, got '{start_paused}'"),
        ));
    }
    if let Some(d) = input("DIAG_LOG") {
        if !qemu_option_path_ok(&d.value) {
            problems.push(note(
                "invalid_socket_path",
                format!(
                    "DIAG_LOG must be an absolute path without commas or spaces: {}",
                    d.value
                ),
            ));
        }
        session_args.extend([
            "-device".to_string(),
            "virtio-serial-device".to_string(),
            "-chardev".to_string(),
            format!("file,id=diag,path={},append=on", d.value),
            "-device".to_string(),
            "virtserialport,chardev=diag,name=org.qengine.diag".to_string(),
        ]);
    }

    // Audio.
    let qemu_audio_off = raw("QEMU_AUDIO") == "off";
    let family_has_card = matches!(
        (dev, ar),
        ("engine", _) | ("mpc", _) | ("mpc-sample", _) | ("headrush", "arm64")
    );
    let kernel_hda = std::fs::read_to_string(format!("{}.info", kernel.path.value))
        .map(|s| s.lines().any(|l| l == "KERNEL_HDA=1"))
        .unwrap_or(false);
    let mut audio_args = Vec::new();
    let (card, reason) = if !family_has_card {
        (None, format!("{dev} on {ar} has no emulated sound card"))
    } else if qemu_audio_off {
        (None, "QEMU_AUDIO=off".to_string())
    } else if engine_vnc.is_none() && (ar != "armhf" || kernel_hda) {
        let timer = match help(&["-device", "hda-output,help"]) {
            Some(h) if h.contains("use-timer") => ",use-timer=false",
            Some(_) => "",
            None => {
                if !probed {
                    warnings.push(note(
                        "audio_unprobed",
                        "whether hda-output takes use-timer was not probed",
                    ));
                }
                ""
            }
        };
        audio_args.extend(split_words(&format!(
            "-device ich9-intel-hda -device hda-output,audiodev={audio_id}{timer},mixer=off"
        )));
        (
            Some("hda".to_string()),
            if ar == "armhf" {
                "the kernel's .info records KERNEL_HDA=1".into()
            } else {
                "arm64 guest".into()
            },
        )
    } else {
        match help(&["-device", "help"]) {
            Some(h) if h.contains("virtio-sound-pci") => {
                audio_args.extend(split_words(&format!(
                    "-device virtio-sound-pci,streams=1,audiodev={audio_id}"
                )));
                (
                    Some("virtio-sound".to_string()),
                    "no HDA-capable kernel recorded, or a Legacy Engine VNC instance".into(),
                )
            }
            Some(_) => {
                warnings.push(note(
                    "no_virtio_sound",
                    "this QEMU has no virtio-sound-pci; the guest boots without audio",
                ));
                (None, "QEMU lacks virtio-sound-pci".into())
            }
            None => {
                audio_args.extend(split_words(&format!(
                    "-device virtio-sound-pci,streams=1,audiodev={audio_id}"
                )));
                (
                    Some("virtio-sound".to_string()),
                    "virtio-sound assumed; QEMU was not probed".into(),
                )
            }
        }
    };
    // run_qemu.sh appends the audiodev whenever the family has a card, even when
    // arch_audio_devices printed no device for it, so QEMU gets a backend with
    // nothing attached.
    if family_has_card && !qemu_audio_off {
        audio_args.push("-audiodev".into());
        audio_args.push(format!("{},id={audio_id}", audio_backend.value));
    }
    let audio = AudioPlan {
        card,
        backend: audio_backend,
        args: audio_args.clone(),
        reason,
    };

    // A session's prefix for MONTERO's channels reaches the guest's service
    // manager, and so Engine and the health collector, as systemd.setenv.
    let montero_session = raw("MONTERO_SESSION");
    if !montero_session.is_empty()
        && (montero_session.len() > 32
            || !montero_session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))
    {
        problems.push(note(
            "montero_session_invalid",
            format!("MONTERO_SESSION '{montero_session}' must be 1 to 32 letters, digits, '.', '_' or '-'"),
        ));
    }
    let mut kernel_extra = raw("KERNEL_EXTRA_ARGS");
    if !montero_session.is_empty() {
        if !kernel_extra.is_empty() {
            kernel_extra.push(' ');
        }
        kernel_extra.push_str(&format!("systemd.setenv=MONTERO_SESSION={montero_session}"));
    }
    let kernel_cmdline = format!(
        "root=UUID={} rw rootwait console=ttyAMA0{} {}",
        root_uuid.clone().unwrap_or_default(),
        if arch_kernel_args.is_empty() {
            String::new()
        } else {
            format!(" {arch_kernel_args}")
        },
        kernel_extra
    );

    let drive = |role: &'static str, raw_image: &str| -> String {
        let id = drive_id(role);
        match overlays.iter().find(|o| o.role == role) {
            Some(o) => format!("if=none,file={},format=qcow2,discard=unmap,id={id}", o.path),
            None => format!("if=none,file={raw_image},format=raw,id={id}"),
        }
    };
    let mut argv = Vec::new();
    if problems.iter().all(|p| p.code == "overlay_missing")
        && let Some(bin) = &qemu_bin
    {
        argv.push(bin.value.clone());
        argv.extend(
            [
                "-machine",
                machine,
                "-accel",
                accel.value.as_str(),
                "-cpu",
                cpu.value.as_str(),
                "-m",
                mem.value.as_str(),
                "-smp",
                smp.value.as_str(),
                "-device",
                gpu.as_str(),
            ]
            .map(str::to_string),
        );
        argv.extend(input_devs.iter().cloned());
        argv.extend(audio_args);
        argv.extend(
            [
                "-kernel",
                kernel.path.value.as_str(),
                "-initrd",
                initrd.path.value.as_str(),
            ]
            .map(str::to_string),
        );
        argv.push("-drive".into());
        argv.push(drive("rootfs", &rootfs.value));
        argv.extend(["-device", "virtio-blk-device,drive=hd", "-drive"].map(str::to_string));
        argv.push(drive("data", &data.value));
        argv.extend(["-device", "virtio-blk-device,drive=data"].map(str::to_string));
        if let Some(sd) = &sd {
            argv.extend(split_words(&format!(
                "-drive {} -device virtio-blk-device,drive=sd",
                drive("sd", &sd.value)
            )));
        }
        for d in &drives {
            let file = match (&d.overlay, d.read_only) {
                (Some(o), _) => format!("if=none,file={o},format=qcow2,discard=unmap,id={}", d.drive_id),
                (None, true) => format!("if=none,file={},format=raw,readonly=on,id={}", d.path, d.drive_id),
                (None, false) => format!("if=none,file={},format=raw,id={}", d.path, d.drive_id),
            };
            argv.extend([
                "-drive".to_string(),
                file,
                "-device".into(),
                format!("virtio-blk-device,drive={},serial={}", d.drive_id, d.serial),
            ]);
        }
        argv.extend([
            "-netdev".to_string(),
            netdev.clone(),
            "-device".into(),
            "virtio-net-pci,netdev=net0".into(),
        ]);
        argv.extend(display_args.iter().cloned());
        argv.extend(session_args);
        argv.extend(["-serial".to_string(), serial.value.clone()]);
        argv.extend(split_words(&raw("QEMU_EXTRA_ARGS")));
        argv.extend(["-append".to_string(), kernel_cmdline.clone()]);
    }

    LaunchPlan {
        inputs,
        ignored,
        device,
        arch,
        qemu: QemuPlan {
            binary: qemu_bin,
            binary_exists,
            machine: machine.to_string(),
            accel,
            cpu,
            mem,
            smp,
        },
        display: DisplayPlan {
            requested: display_requested,
            mode: mode_name,
            virgl,
            needs_gl,
            qemu_serves_gl,
            changes,
            rendernode,
            screen,
            outputs,
            gpu_device: gpu,
            args: display_args,
        },
        disks,
        layer_dir,
        overlays,
        drives,
        loadvm,
        paused,
        kernel,
        initrd,
        root_uuid,
        forwards,
        listeners,
        network,
        audio,
        serial,
        snapshot,
        kernel_cmdline,
        qemu_argv: argv,
        overrides,
        warnings,
        problems,
    }
}

/// How far something is known to work, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    /// Allowed, and nobody has reported it working.
    Untested,
    /// Refused where it is asked for.
    Unsupported,
}

/// What a launch allows of layers and snapshots.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotSupport {
    pub layers: Support,
    pub snapshots: Support,
    /// Everything that keeps snapshots from being supported.
    pub reasons: Vec<Note>,
    /// What is known about snapshots of this guest however far they are supported.
    pub notes: Vec<Note>,
}

/// Whether the guest `plan` starts can be snapshotted and resumed. Layers ask
/// nothing of the machine, only of its disks. `product` is the recorded code.
pub fn snapshot_support(plan: &LaunchPlan, product: Option<&str>) -> SnapshotSupport {
    let (device, arch) = (plan.device.value.as_str(), plan.arch.value.as_str());
    let mut found: Vec<(Support, Note)> = Vec::new();
    if plan.display.needs_gl {
        found.push((
            Support::Unsupported,
            note(
                "virgl",
                format!(
                    "{} renders on the host's GPU, whose state QEMU cannot save; start with --display vnc or --no-gl",
                    plan.display.mode
                ),
            ),
        ));
    }
    if plan.audio.card.as_deref() == Some("virtio-sound") {
        found.push((
            Support::Unsupported,
            note(
                "virtio_sound",
                format!(
                    "the guest's sound card is virtio-sound, whose state QEMU cannot save{}",
                    // The one case where another kernel gives the guest hda.
                    if arch == "armhf" && !plan.forwards.iter().any(|f| f.id == "engine-vnc") {
                        "; with the kernel get_kernel.sh builds by default it has hda instead"
                    } else {
                        ""
                    }
                ),
            ),
        ));
    }
    // ACCEL may carry options, as tcg,thread=multi does.
    match plan.qemu.accel.value.split(',').next().unwrap_or("") {
        // Raspberry Pi 400s on QEMU 10.0.13: JC11S 5.4.0, also while playing, and ACVA
        // 3.11.0, whose audio watchdog killed nothing in any restore there.
        "kvm" if arch == "armhf" && matches!(product, Some("JC11S" | "ACVA")) => {}
        "kvm" => found.push((
            Support::Untested,
            note(
                "product_untested_kvm",
                format!(
                    "under KVM, snapshots have been tried on armv7 JC11S and ACVA, not on {} on {arch}",
                    product.unwrap_or("an unrecorded product")
                ),
            ),
        )),
        "tcg" if matches!(product, Some("ADA2" | "ADA2S")) => found.push((
            Support::Untested,
            note("product_untested", "snapshots of Force have not been tried"),
        )),
        "tcg" if matches!(device, "engine" | "mpc" | "mpc-sample") => {}
        "tcg" => found.push((
            Support::Untested,
            note(
                "family_untested",
                format!("snapshots of a {device} guest have not been tried"),
            ),
        )),
        "hvf" if arch == "arm64" && matches!(product, Some("JP24" | "ACVG")) => {}
        "hvf" => found.push((
            Support::Untested,
            note(
                "product_untested_hvf",
                format!(
                    "under HVF, snapshots have been tried on arm64 JP24 and ACVG, not on {} on {arch}",
                    product.unwrap_or("an unrecorded product")
                ),
            ),
        )),
        other => found.push((
            Support::Untested,
            note(
                "accel_untested",
                format!("snapshots under the {other} accelerator have not been tried"),
            ),
        )),
    }

    let mut notes = Vec::new();
    if device == "mpc" {
        notes.push(note(
            "mpc_under_load",
            "snapshots of MPC have only been tried while it was idle",
        ));
        if arch == "armhf" {
            notes.push(note(
                "mpc_gen1_restores",
                "MPC's audio watchdog can kill one of its threads after a restore on Gen 1",
            ));
        }
    }
    notes.push(note(
        "same_host",
        "a snapshot resumes only on the host and QEMU that made it",
    ));
    SnapshotSupport {
        layers: Support::Supported,
        snapshots: found.iter().map(|(s, _)| *s).max().unwrap_or(Support::Supported),
        reasons: found.into_iter().map(|(_, n)| n).collect(),
        notes,
    }
}
