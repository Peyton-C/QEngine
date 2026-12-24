//! What a layer or a snapshot was made against, and whether it still is.
//!
//! An overlay holds only the clusters the guest changed, so it is garbage over
//! any other base image. Saved VM state is stricter still: QEMU loads it into
//! the machine its command line builds and checks little of it, so everything
//! the guest can see of that machine is recorded and compared before a restore
//! is tried. What only the host sees, disk paths, ports, sockets, the audio
//! backend, is left out, since a restore changes all of it.
//!
//! Both sides of a comparison come from a launch plan, the one a session
//! recorded when it started or the one just resolved, plus a few facts read
//! from the QEMU binary, the kernels and the host.

use crate::error::{Error, Result};
use crate::firmware::hex;
use crate::host;
use crate::launch::LaunchPlan;
use crate::session;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How much of a base image head_sha256 covers. ext4 keeps its superblock here
/// and rewrites it on every read-write mount, so an image that was booted and
/// then given its old mtime back is still noticed.
const HEAD: u64 = 64 << 10;

// ---- plans -----------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Text {
    value: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PlanFile {
    role: String,
    path: Text,
    size: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PlanDrive {
    serial: String,
    read_only: bool,
    path: String,
    size: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PlanQemu {
    binary: Option<Text>,
    machine: String,
    accel: Text,
    cpu: Text,
    mem: Text,
    smp: Text,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PlanProblem {
    message: String,
}

/// The parts of a launch plan read here.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PlanParts {
    device: Text,
    arch: Text,
    qemu: PlanQemu,
    disks: Vec<PlanFile>,
    drives: Vec<PlanDrive>,
    kernel: PlanFile,
    initrd: PlanFile,
    kernel_cmdline: String,
    qemu_argv: Vec<String>,
    problems: Vec<PlanProblem>,
}

impl PlanParts {
    /// The instance's writable disks, by role and absolute path.
    pub fn disks(&self) -> Vec<(String, PathBuf)> {
        self.disks
            .iter()
            .map(|d| (d.role.clone(), absolute(&d.path.value)))
            .collect()
    }

    /// The QEMU binary, looked up on PATH when the plan has a bare name, as
    /// run_qemu.sh's exec does.
    pub fn qemu_binary(&self) -> Result<PathBuf> {
        let name = self.qemu.binary.as_ref().map_or("", |b| &b.value);
        host::which(name, std::env::var_os("PATH").as_ref())
            .ok_or_else(|| Error::invalid("qemu_not_found", format!("no QEMU binary at '{name}'")))
    }
}

/// A launch plan as just resolved, or as a session recorded it. Making a
/// snapshot has only the recorded one: the instance may have been changed
/// since the session started.
pub trait Plan {
    fn parts(&self) -> Result<PlanParts>;
}

impl Plan for LaunchPlan {
    fn parts(&self) -> Result<PlanParts> {
        // Through the form a session records, so both kinds are read alike.
        serde_json::to_value(self).expect("plans serialize").parts()
    }
}

impl Plan for Value {
    fn parts(&self) -> Result<PlanParts> {
        PlanParts::deserialize(self).map_err(|e| {
            Error::internal(
                "launch_plan_invalid",
                format!("a recorded launch plan cannot be read: {e}"),
            )
        })
    }
}

fn absolute(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path))
}

// ---- mismatches ------------------------------------------------------------

/// One thing that is not as it was recorded. For a base image both values hold
/// only what differs, so an mtime alone can be told from other contents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mismatch {
    pub field: String,
    /// As recorded in the layer or the snapshot. Null when it had none.
    pub snapshot: Value,
    pub current: Value,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (was, is) = (&self.snapshot, &self.current);
        // Two lists of devices are mostly alike, so only the first pair that
        // differs is worth a reader's time.
        let (was, is) = match (was, is) {
            (Value::Array(a), Value::Array(b)) => {
                let i = a.iter().zip(b).take_while(|(x, y)| x == y).count();
                (a.get(i).unwrap_or(&Value::Null), b.get(i).unwrap_or(&Value::Null))
            }
            other => other,
        };
        write!(f, "{} was {}, is {}", self.field, shown(was), shown(is))
    }
}

fn shown(v: &Value) -> String {
    match v {
        Value::Null => "absent".into(),
        Value::String(s) if s.is_empty() => "empty".into(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

/// The first mismatch in full and the names of the rest.
pub fn describe(mismatches: &[Mismatch]) -> String {
    let Some((first, rest)) = mismatches.split_first() else {
        return "nothing differs".into();
    };
    if rest.is_empty() {
        return first.to_string();
    }
    let names: Vec<&str> = rest.iter().map(|m| m.field.as_str()).collect();
    format!("{first}; also different: {}", names.join(", "))
}

/// The refusal of a layer whose base images are not the ones under it.
pub fn base_changed(layer: &str, mismatches: &[Mismatch]) -> Error {
    Error::conflict(
        "base_changed",
        format!(
            "layer {layer} was made over other base images: {}",
            describe(mismatches)
        ),
    )
    .with_details(json!({ "layer": layer, "mismatches": mismatches }))
}

/// The refusal of a snapshot this launch could not resume. A changed base image
/// has the code it has for a layer: no other launch would do either.
pub fn incompatible(snapshot: &str, mismatches: &[Mismatch], launched_with: &impl Serialize) -> Error {
    let (code, why) = if mismatches.iter().any(|m| m.field.starts_with("base.")) {
        ("base_changed", "was made over other base images")
    } else {
        ("snapshot_incompatible", "cannot resume in this launch")
    };
    Error::conflict(code, format!("snapshot {snapshot} {why}: {}", describe(mismatches)))
        .with_details(json!({ "snapshot": snapshot, "mismatches": mismatches, "launched_with": launched_with }))
}

// ---- base images -----------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BaseDisk {
    pub role: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    pub head_sha256: String,
    /// Fields a later qengine wrote, kept on rewrite. The same everywhere below.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The instance's own images, as they were when something was put on top.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Base {
    /// None for an instance built before build identity.
    pub build_id: Option<String>,
    pub disks: Vec<BaseDisk>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn base_disk(role: &str, path: &Path) -> std::io::Result<BaseDisk> {
    let file = File::open(path)?;
    let m = file.metadata()?;
    let mut head = Vec::new();
    file.take(HEAD).read_to_end(&mut head)?;
    Ok(BaseDisk {
        role: role.to_string(),
        path: path.to_path_buf(),
        size: m.len(),
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        head_sha256: hex(&Sha256::digest(&head)),
        extra: BTreeMap::new(),
    })
}

/// Fingerprint the instance's disks, to record them under something new. An
/// image that cannot be read is an error.
pub fn base_of(plan: &impl Plan, build_id: Option<&str>) -> Result<Base> {
    let mut disks = Vec::new();
    for (role, path) in plan.parts()?.disks() {
        disks.push(base_disk(&role, &path).map_err(|e| Error::io("reading", &path, e))?);
    }
    Ok(Base {
        build_id: build_id.map(str::to_string),
        disks,
        extra: BTreeMap::new(),
    })
}

/// The same for a report. An image that cannot be read is left out, and so is
/// named as absent by differences().
pub fn base_now(plan: &impl Plan, build_id: Option<&str>) -> Result<Base> {
    let disks = plan.parts()?.disks();
    Ok(Base {
        build_id: build_id.map(str::to_string),
        disks: disks.iter().filter_map(|(r, p)| base_disk(r, p).ok()).collect(),
        extra: BTreeMap::new(),
    })
}

impl Base {
    /// Whether every image is still what it was, wherever the instance's
    /// settings point now. Nothing brings back what lies on one that is not. An
    /// image that is away may return.
    pub fn intact(&self) -> bool {
        self.disks.iter().all(|was| {
            base_disk(&was.role, &was.path).map_or(true, |is| {
                (is.size, is.mtime_ns, &is.head_sha256) == (was.size, was.mtime_ns, &was.head_sha256)
            })
        })
    }

    /// Whether an image is among `now`'s too, by whatever path: the instance's
    /// settings may reach the same file through a link, or have followed one
    /// that was moved, which then only its fingerprint shows.
    pub fn shares_a_disk(&self, now: &Base) -> bool {
        let file = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        self.disks.iter().any(|a| {
            let was = file(&a.path);
            now.disks.iter().any(|b| {
                a.path == b.path
                    || match was {
                        Some(_) => was == file(&b.path),
                        None => (a.size, a.mtime_ns, &a.head_sha256) == (b.size, b.mtime_ns, &b.head_sha256),
                    }
            })
        })
    }

    /// What `now` has otherwise, as base.build_id and base.ROLE.
    pub fn differences(&self, now: &Base) -> Vec<Mismatch> {
        let mut out = Vec::new();
        if self.build_id != now.build_id {
            out.push(Mismatch {
                field: "base.build_id".into(),
                snapshot: json!(self.build_id),
                current: json!(now.build_id),
            });
        }
        for was in &self.disks {
            let Some(is) = now.disks.iter().find(|d| d.role == was.role) else {
                out.push(Mismatch {
                    field: format!("base.{}", was.role),
                    snapshot: json!({ "path": was.path }),
                    current: Value::Null,
                });
                continue;
            };
            let (mut a, mut b) = (Map::new(), Map::new());
            let mut differ = |key: &str, x: Value, y: Value| {
                if x != y {
                    a.insert(key.into(), x);
                    b.insert(key.into(), y);
                }
            };
            // The path too: an overlay names its base by absolute path, so in
            // a checkout that was moved it opens the old one or nothing.
            differ("path", json!(was.path), json!(is.path));
            differ("size", json!(was.size), json!(is.size));
            differ("mtime_ns", json!(was.mtime_ns), json!(is.mtime_ns));
            differ("head_sha256", json!(was.head_sha256), json!(is.head_sha256));
            if !a.is_empty() {
                out.push(Mismatch {
                    field: format!("base.{}", was.role),
                    snapshot: Value::Object(a),
                    current: Value::Object(b),
                });
            }
        }
        for is in now
            .disks
            .iter()
            .filter(|d| !self.disks.iter().any(|w| w.role == d.role))
        {
            out.push(Mismatch {
                field: format!("base.{}", is.role),
                snapshot: Value::Null,
                current: json!({ "path": is.path }),
            });
        }
        out
    }
}

// ---- facts -----------------------------------------------------------------

/// The QEMU a plan runs, by its path.
pub fn qemu_binary(plan: &impl Plan) -> Result<PathBuf> {
    plan.parts()?.qemu_binary()
}

/// What a plan does not say of a launch and only the files and host do.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    /// 10.2.2, as QMP's query-version has it.
    pub qemu_version: String,
    /// The distributor's string, qemu-10.2.2-1.fc44. Empty for a QEMU built
    /// from a release without one.
    pub qemu_package: String,
    pub qemu_sha256: String,
    /// The machine type behind its alias, virt-10.2 for virt. A newer QEMU
    /// moves the alias and with it the state a snapshot holds.
    pub machine: String,
    pub kernel_sha256: String,
    pub initrd_sha256: String,
    pub host: String,
}

/// Hash the kernels and the QEMU binary and ask that binary for its version
/// and machine types. Takes a second or so and runs the plan's QEMU, one
/// instance.env chose included, so it is for a launch about to happen, not for
/// a plain inspection, and is called before any short lock is taken.
pub fn facts(plan: &impl Plan) -> Result<Facts> {
    let parts = plan.parts()?;
    let qemu = parts.qemu_binary()?;
    let ask = |args: &[&str]| host::run_query(&qemu, args, Duration::from_secs(10)).unwrap_or_default();
    let failed = |what: &str| {
        Error::unsupported(
            "qemu_query_failed",
            format!(
                "{} did not answer {what}, so a snapshot cannot be matched to it",
                qemu.display()
            ),
        )
        .with_details(json!({ "path": qemu }))
    };
    let (qemu_version, qemu_package) = parse_version(&ask(&["--version"])).ok_or_else(|| failed("--version"))?;
    let machine = parts.qemu.machine.split(',').next().unwrap_or("");
    let machine = resolve_machine(&ask(&["-machine", "help"]), machine).ok_or_else(|| failed("-machine help"))?;
    Ok(Facts {
        qemu_version,
        qemu_package,
        qemu_sha256: file_sha256(&qemu)?,
        machine,
        kernel_sha256: file_sha256(&absolute(&parts.kernel.path.value))?,
        initrd_sha256: file_sha256(&absolute(&parts.initrd.path.value))?,
        host: host_id(),
    })
}

/// Which files facts() reads and what they are now, cheap enough to ask again:
/// kernels are shared, so a build of any instance replaces them, and no lock a
/// start holds keeps it from that.
pub fn sources(plan: &impl Plan) -> Result<Vec<(PathBuf, [i128; 4])>> {
    let parts = plan.parts()?;
    [
        parts.qemu_binary()?,
        absolute(&parts.kernel.path.value),
        absolute(&parts.initrd.path.value),
    ]
    .into_iter()
    .map(|p| {
        let m = std::fs::metadata(&p).map_err(|e| Error::io("reading", &p, e))?;
        let ns = |s: i64, n: i64| s as i128 * 1_000_000_000 + n as i128;
        let now = [
            m.ino() as i128,
            m.len() as i128,
            ns(m.mtime(), m.mtime_nsec()),
            ns(m.ctime(), m.ctime_nsec()),
        ];
        Ok((p, now))
    })
    .collect()
}

/// "QEMU emulator version 10.2.2 (qemu-10.2.2-1.fc44)", the package optional.
fn parse_version(text: &str) -> Option<(String, String)> {
    let rest = text.lines().next()?.split_once("version ")?.1.trim();
    let (version, package) = match rest.split_once(' ') {
        Some((v, p)) => (v, p.trim()),
        None => (rest, ""),
    };
    if version.is_empty() {
        return None;
    }
    let package = package.strip_prefix('(').unwrap_or(package);
    let package = package.strip_suffix(')').unwrap_or(package);
    Some((version.to_string(), package.to_string()))
}

/// The versioned type of a machine from `-machine help`, None when this QEMU
/// does not list it.
fn resolve_machine(help: &str, name: &str) -> Option<String> {
    let line = help.lines().find(|l| l.split_whitespace().next() == Some(name))?;
    let alias = line
        .rsplit_once("(alias of ")
        .and_then(|(_, a)| a.split_once(')'))
        .map(|(a, _)| a.trim());
    Some(alias.unwrap_or(name).to_string())
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    File::open(path)
        .and_then(|f| std::io::copy(&mut std::io::BufReader::with_capacity(1 << 20, f), &mut hash))
        .map_err(|e| Error::io("reading", path, e))?;
    Ok(hex(&hash.finalize()))
}

/// This host, as a hash that gives nothing away about it. TCG's own state is
/// not host-bound, but nothing here was tried across two, and KVM and HVF
/// state is.
pub fn host_id() -> String {
    hashed_host(&machine_id().unwrap_or_else(session::hostname))
}

fn hashed_host(id: &str) -> String {
    hex(&Sha256::digest(format!("qengine-snapshot:{id}")))[..16].to_string()
}

/// A container image often has no /etc/machine-id, or an empty one.
#[cfg(target_os = "linux")]
fn machine_id() -> Option<String> {
    let id = std::fs::read_to_string("/etc/machine-id").ok()?;
    let id = id.trim();
    (!id.is_empty() && id != "uninitialized").then(|| id.to_string())
}

/// Not tried: this has only been built and run on Linux.
#[cfg(target_os = "macos")]
fn machine_id() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut size = buf.len();
    // SAFETY: sysctlbyname writes at most `size` bytes into the buffer.
    let ok = unsafe {
        libc::sysctlbyname(
            c"kern.uuid".as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    let id: String = buf[..size.min(buf.len())]
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| *b as char)
        .collect();
    (ok && !id.is_empty()).then_some(id)
}

// ---- compatibility ---------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatDisk {
    pub role: String,
    pub drive_id: String,
    pub virtual_size: u64,
}

/// A drive attached with `start --drive`. Its serial is among the devices as
/// well, and whether it is read-only only in its -drive option, which is left out
/// for the host's path in it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatDrive {
    pub serial: String,
    pub read_only: bool,
    pub virtual_size: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Guest {
    pub arch: String,
    pub device: String,
    pub product: Option<String>,
}

/// Everything about a launch that saved VM state depends on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compat {
    pub build_id: Option<String>,
    pub kernel_sha256: String,
    pub initrd_sha256: String,
    pub qemu_version: String,
    pub qemu_package: String,
    pub qemu_sha256: String,
    /// Bare, tcg for tcg,thread=multi.
    pub accel: String,
    pub cpu: String,
    pub memory_mib: u64,
    /// What MEM adds after the size, as slots and maxmem.
    pub memory_options: Vec<String>,
    pub smp: String,
    pub machine: String,
    pub machine_options: Vec<String>,
    pub devices: Vec<String>,
    pub kernel_cmdline: String,
    pub disks: Vec<CompatDisk>,
    pub drives: Vec<CompatDrive>,
    pub guest: Guest,
    pub host: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// What a field reads as when a snapshot.json does not have it.
///
/// The fields here have been recorded from the first version, so a file
/// without one is damaged, and NOT_RECORDED or a zero matches no launch. A
/// field added later gets the value every launch had until then, so snapshots
/// made before it go on comparing equal.
impl Default for Compat {
    fn default() -> Compat {
        let not_recorded = || NOT_RECORDED.to_string();
        Compat {
            // A snapshot of an instance built before build identity has none.
            build_id: None,
            kernel_sha256: not_recorded(),
            initrd_sha256: not_recorded(),
            qemu_version: not_recorded(),
            // Upstream's own releases carry no package string.
            qemu_package: String::new(),
            qemu_sha256: not_recorded(),
            accel: not_recorded(),
            cpu: not_recorded(),
            memory_mib: 0,
            // run_qemu.sh's MEM is a bare size unless someone adds to it.
            memory_options: Vec::new(),
            smp: not_recorded(),
            machine: not_recorded(),
            machine_options: Vec::new(),
            devices: Vec::new(),
            kernel_cmdline: not_recorded(),
            disks: Vec::new(),
            // There was no way to attach one.
            drives: Vec::new(),
            guest: Guest::default(),
            host: not_recorded(),
            extra: BTreeMap::new(),
        }
    }
}

pub const NOT_RECORDED: &str = "not recorded";

impl Compat {
    /// The compatibility record of a launch. At create the caller
    /// checks `machine` against what the running QEMU answers.
    pub fn of(plan: &impl Plan, facts: &Facts, build_id: Option<&str>, product: Option<&str>) -> Result<Compat> {
        let p = plan.parts()?;
        if p.qemu_argv.is_empty() {
            let why: Vec<&str> = p.problems.iter().map(|n| n.message.as_str()).collect();
            return Err(Error::invalid(
                "launch_not_resolved",
                format!(
                    "the launch has no QEMU command line to compare a snapshot with: {}",
                    why.join("; ")
                ),
            ));
        }
        let (memory_mib, memory_options) = parse_memory(&p.qemu.mem.value).ok_or_else(|| {
            Error::invalid(
                "invalid_memory",
                format!("MEM={} is not a whole number of MiB", p.qemu.mem.value),
            )
        })?;
        let mut machine_options: Vec<String> = p.qemu.machine.split(',').skip(1).map(str::to_string).collect();
        machine_options.sort();
        let mut disks = Vec::new();
        for d in &p.disks {
            let size = d
                .size
                .ok_or_else(|| Error::invalid("image_missing", format!("required image missing: {}", d.path.value)))?;
            disks.push(CompatDisk {
                role: d.role.clone(),
                drive_id: crate::launch::drive_id(&d.role).to_string(),
                // QEMU rounds a raw image up to whole sectors.
                virtual_size: size.div_ceil(512) * 512,
            });
        }
        Ok(Compat {
            build_id: build_id.map(str::to_string),
            kernel_sha256: facts.kernel_sha256.clone(),
            initrd_sha256: facts.initrd_sha256.clone(),
            qemu_version: facts.qemu_version.clone(),
            qemu_package: facts.qemu_package.clone(),
            qemu_sha256: facts.qemu_sha256.clone(),
            accel: p.qemu.accel.value.split(',').next().unwrap_or("").to_string(),
            cpu: p.qemu.cpu.value,
            memory_mib,
            memory_options,
            smp: p.qemu.smp.value,
            machine: facts.machine.clone(),
            machine_options,
            devices: p
                .qemu_argv
                .windows(2)
                .filter(|w| w[0] == "-device")
                .map(|w| w[1].clone())
                .collect(),
            kernel_cmdline: p.kernel_cmdline,
            disks,
            drives: p
                .drives
                .iter()
                .map(|d| {
                    Ok(CompatDrive {
                        serial: d.serial.clone(),
                        read_only: d.read_only,
                        virtual_size: d
                            .size
                            .ok_or_else(|| Error::invalid("drive_missing", format!("no image file at {}", d.path)))?,
                    })
                })
                .collect::<Result<_>>()?,
            guest: Guest {
                arch: p.arch.value,
                device: p.device.value,
                product: product.map(str::to_string),
            },
            host: facts.host.clone(),
            extra: BTreeMap::new(),
        })
    }
}

/// QEMU's -m: a size in MiB unless it has a suffix, then options. None when it
/// is not a whole number of MiB, which no instance uses.
fn parse_memory(text: &str) -> Option<(u64, Vec<String>)> {
    let mut parts = text.split(',');
    let first = parts.next()?;
    let size = first.strip_prefix("size=").unwrap_or(first);
    let digits = size.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let n: u64 = digits.parse().ok()?;
    let mib = match size[digits.len()..].to_ascii_lowercase().as_str() {
        "" | "m" => n,
        "g" => n.checked_mul(1 << 10)?,
        "t" => n.checked_mul(1 << 20)?,
        "k" if n % (1 << 10) == 0 => n >> 10,
        "b" if n % (1 << 20) == 0 => n >> 20,
        _ => return None,
    };
    let mut options: Vec<String> = parts.map(str::to_string).collect();
    options.sort();
    Some((mib, options))
}

/// Every field that differs, in the order they are recorded.
pub fn compare(snapshot: &Compat, now: &Compat) -> Vec<Mismatch> {
    let mut out = Vec::new();
    macro_rules! differ {
        ($($field:ident),* $(,)?) => {
            $(if snapshot.$field != now.$field {
                out.push(Mismatch {
                    field: stringify!($field).into(),
                    snapshot: json!(snapshot.$field),
                    current: json!(now.$field),
                });
            })*
        };
    }
    // `extra` is left out: a field this version does not know it cannot have
    // worked out for the launch either.
    differ!(
        build_id,
        kernel_sha256,
        initrd_sha256,
        qemu_version,
        qemu_package,
        qemu_sha256,
        accel,
        cpu,
        memory_mib,
        memory_options,
        smp,
        machine,
        machine_options,
        devices,
        kernel_cmdline,
        disks,
        drives,
        guest,
        host,
    );
    out
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::envfile::EnvFile;
    use crate::ext4::fake_superblock;
    use crate::host::FixedHost;
    use crate::instance::Repo;
    use crate::launch::{self, LaunchRequest};
    use std::fs;
    use std::process::{Command, Stdio};

    /// The first line of `qemu-system-aarch64 --version` and the lines around
    /// virt of `-machine help`, from Fedora 44's 10.2.2.
    pub const VERSION: &str = "QEMU emulator version 10.2.2 (qemu-10.2.2-1.fc44)\n\
        Copyright (c) 2003-2025 Fabrice Bellard and the QEMU Project developers\n";
    pub const MACHINES: &str = "Supported machines are:\n\
        xlnx-versal-virt     AMD Versal Virtual development board (alias of amd-versal-virt)\n\
        amd-versal-virt      AMD Versal Virtual development board\n\
        virt-10.1            QEMU 10.1 ARM Virtual Machine\n\
        virt                 QEMU 10.2 ARM Virtual Machine (alias of virt-10.2)\n\
        virt-10.2            QEMU 10.2 ARM Virtual Machine\n\
        virt-5.0             QEMU 5.0 ARM Virtual Machine (deprecated)\n";

    /// An executable shell script, written by a child: a test in another thread
    /// that forks while this process has it open for writing would keep it
    /// open, and running it would fail with ETXTBSY.
    pub fn script(path: &Path, body: &str) {
        let mut child = Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, format!("#!/bin/sh\n{body}\n").as_bytes()).unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }

    /// A checkout in a temporary directory with one instance, `i`, and a QEMU
    /// that answers the two queries a snapshot needs. Removed when dropped.
    pub struct Checkout {
        pub root: PathBuf,
        pub repo: Repo,
    }

    impl Checkout {
        pub fn new() -> Checkout {
            let root = std::env::temp_dir().join(format!("qengine-store-{}", session::new_id().unwrap()));
            let dir = root.join("build/instances/i");
            fs::create_dir_all(&dir).unwrap();
            let root = root.canonicalize().unwrap();
            let dir = root.join("build/instances/i");
            let mut rootfs = fake_superblock("7c54c072-43bb-4669-b51d-01df187ce540");
            rootfs.resize(256 << 10, 0);
            fs::write(dir.join("rootfs.img"), rootfs).unwrap();
            fs::write(dir.join("data.img"), vec![1u8; 100_000]).unwrap();
            fs::write(root.join("kernel"), b"kernel").unwrap();
            fs::write(root.join("initrd"), b"initrd").unwrap();
            let qemu = root.join("qemu-system-aarch64");
            script(
                &qemu,
                &format!(
                    "case \"$*\" in --version) cat <<'E'\n{VERSION}E\n;; '-machine help') cat <<'E'\n{MACHINES}E\n;; *) exit 1;; esac"
                ),
            );
            fs::write(
                dir.join("instance.env"),
                format!(
                    "DEVICE=engine\nARCH=arm64\nPRODUCT_CODE=JP24\nDISPLAY_MODE=vnc\n\
                     ROOTFS_IMG={0}/rootfs.img\nDATA_IMG={0}/data.img\nSD_IMG=\n\
                     KERNEL_IMG={1}/kernel\nINITRD_IMG={1}/initrd\n",
                    dir.display(),
                    root.display()
                ),
            )
            .unwrap();
            Checkout {
                repo: Repo { root: root.clone() },
                root,
            }
        }

        pub fn image(&self, name: &str) -> PathBuf {
            self.repo.instances_dir().join("i").join(name)
        }

        /// The launch on a Linux PC, with these set in the environment.
        pub fn plan(&self, env: &[(&str, &str)]) -> LaunchPlan {
            let file = EnvFile::parse(&fs::read_to_string(self.image("instance.env")).unwrap()).unwrap();
            let qemu = self.root.join("qemu-system-aarch64");
            let mut caller_env: BTreeMap<String, String> =
                env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            caller_env.insert("QEMU_BIN".into(), qemu.display().to_string());
            let host = FixedHost {
                os: "Linux".into(),
                machine: "x86_64".into(),
                executables: [
                    (qemu.display().to_string(), qemu),
                    ("dumpe2fs".into(), "/sbin/dumpe2fs".into()),
                ]
                .into(),
                ..FixedHost::default()
            };
            let request = LaunchRequest {
                repo_root: self.root.clone(),
                caller_env,
                ..LaunchRequest::default()
            };
            let plan = launch::resolve(&file, &request, &host);
            assert!(plan.problems.is_empty(), "{:?}", plan.problems);
            plan
        }
    }

    impl Drop for Checkout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Checkout, MACHINES, VERSION, script};
    use super::*;
    use std::fs;
    use std::time::SystemTime;

    fn compat(c: &Checkout, env: &[(&str, &str)]) -> Compat {
        let plan = c.plan(env);
        Compat::of(&plan, &facts(&plan).unwrap(), Some("b1"), Some("JP24")).unwrap()
    }

    fn fields(m: &[Mismatch]) -> Vec<&str> {
        m.iter().map(|m| m.field.as_str()).collect()
    }

    #[test]
    fn reads_a_real_qemus_answers() {
        assert_eq!(
            parse_version(VERSION).unwrap(),
            ("10.2.2".into(), "qemu-10.2.2-1.fc44".into())
        );
        // Homebrew's is built from the release and names no package.
        assert_eq!(
            parse_version("QEMU emulator version 10.2.0\nCopyright").unwrap(),
            ("10.2.0".into(), String::new())
        );
        assert!(parse_version("").is_none());
        assert_eq!(resolve_machine(MACHINES, "virt").unwrap(), "virt-10.2");
        assert_eq!(resolve_machine(MACHINES, "virt-5.0").unwrap(), "virt-5.0");
        assert_eq!(
            resolve_machine(MACHINES, "xlnx-versal-virt").unwrap(),
            "amd-versal-virt"
        );
        assert!(resolve_machine(MACHINES, "virt-1").is_none());
        assert!(resolve_machine("", "virt").is_none());
    }

    #[test]
    fn facts_come_from_the_plans_own_files() {
        let c = Checkout::new();
        let f = facts(&c.plan(&[])).unwrap();
        assert_eq!((f.qemu_version.as_str(), f.machine.as_str()), ("10.2.2", "virt-10.2"));
        assert_eq!(f.kernel_sha256, hex(&Sha256::digest(b"kernel")));
        assert_eq!(f.initrd_sha256, hex(&Sha256::digest(b"initrd")));
        assert_eq!(f.host, host_id());
        assert_eq!(f.host.len(), 16);
        assert_eq!(hashed_host("a").len(), 16);
        assert_ne!(hashed_host("a"), hashed_host("b"));

        // A QEMU that answers nothing is not guessed about.
        script(&c.root.join("qemu-system-aarch64"), "exit 1");
        assert_eq!(facts(&c.plan(&[])).unwrap_err().code, "qemu_query_failed");
    }

    #[test]
    fn a_recorded_plan_reads_as_the_resolved_one() {
        let c = Checkout::new();
        let plan = c.plan(&[]);
        let recorded: Value = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        let f = facts(&recorded).unwrap();
        assert_eq!(f, facts(&plan).unwrap());
        assert_eq!(
            Compat::of(&recorded, &f, Some("b1"), None).unwrap(),
            Compat::of(&plan, &f, Some("b1"), None).unwrap()
        );
        assert_eq!(base_of(&recorded, None).unwrap(), base_of(&plan, None).unwrap());
    }

    #[test]
    fn what_a_launch_changes_is_named() {
        let c = Checkout::new();
        let was = compat(&c, &[]);
        assert_eq!((was.memory_mib, was.smp.as_str()), (4096, "8"));
        assert_eq!((was.machine.as_str(), was.accel.as_str()), ("virt-10.2", "tcg"));
        assert_eq!(was.machine_options, ["highmem=on"]);
        assert_eq!(was.disks[0].drive_id, "hd");
        // 100,000 bytes is not a whole number of sectors.
        assert_eq!(was.disks[1].virtual_size, 100_352);
        assert!(was.devices.iter().any(|d| d == "virtio-blk-device,drive=hd"));
        assert!(compare(&was, &compat(&c, &[])).is_empty());

        // The same launch, spelled otherwise or listening elsewhere.
        for same in [
            ("MEM", "4G"),
            ("MEM", "size=4096M"),
            ("ACCEL", "tcg,thread=multi"),
            ("SSH_PORT", "2300"),
            ("VNC_DISPLAY", "9"),
            ("HOSTFWD", "tcp:127.0.0.1:8086-:80"),
            ("AUDIODEV_BACKEND", "none"),
            ("DISPLAY_MODE", "sdl"),
        ] {
            assert_eq!(compare(&was, &compat(&c, &[same])), [], "{same:?}");
        }
        for (change, field) in [
            (("MEM", "2048"), "memory_mib"),
            (("MEM", "4G,slots=2,maxmem=8G"), "memory_options"),
            (("SMP", "4"), "smp"),
            (("CPU", "cortex-a72"), "cpu"),
            (("ACCEL", "kvm"), "accel"),
            (("SCREEN", "800x600"), "devices"),
            (("GPU_MAX_OUTPUTS", "2"), "devices"),
            (("QEMU_AUDIO", "off"), "devices"),
            (("MONTERO_SESSION", "abcdefghij"), "kernel_cmdline"),
            (("KERNEL_EXTRA_ARGS", "quiet"), "kernel_cmdline"),
        ] {
            assert_eq!(fields(&compare(&was, &compat(&c, &[change]))), [field], "{change:?}");
        }
    }

    /// Through the serialized form, so a field added to Compat and forgotten in
    /// compare() fails here.
    #[test]
    fn every_field_is_compared_and_kept() {
        let c = Checkout::new();
        let was = compat(&c, &[]);
        let v = serde_json::to_value(&was).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 19);
        for key in keys {
            let mut changed = v.clone();
            changed[key] = match &v[key] {
                Value::Null | Value::String(_) => json!("other"),
                Value::Number(n) => json!(n.as_u64().unwrap() + 1),
                Value::Array(a) => match a.first() {
                    Some(Value::Object(_)) => json!(a[1..]),
                    None if key == "drives" => json!([{ "serial": "qengine-0123456789ab" }]),
                    _ => json!(["other"]),
                },
                _ => json!({ "arch": "armhf", "device": "engine", "product": "JP07" }),
            };
            let now: Compat = serde_json::from_value(changed).unwrap();
            let m = compare(&was, &now);
            assert_eq!(fields(&m), [key.as_str()]);
            assert_eq!(m[0].snapshot, v[key]);
            assert_ne!(m[0].current, v[key]);
        }
    }

    #[test]
    fn a_missing_field_reads_as_its_default() {
        let c = Checkout::new();
        let mut was = compat(&c, &[]);
        // A QEMU without a package string and a MEM of nothing but a size: an
        // older file without these fields says the same.
        was.qemu_package = String::new();
        let mut v = serde_json::to_value(&was).unwrap();
        for key in ["qemu_package", "memory_options"] {
            v.as_object_mut().unwrap().remove(key);
        }
        let old: Compat = serde_json::from_value(v.clone()).unwrap();
        assert!(compare(&old, &was).is_empty());

        // One that is always recorded says so rather than matching anything.
        v.as_object_mut().unwrap().remove("machine");
        let damaged: Compat = serde_json::from_value(v).unwrap();
        let m = compare(&damaged, &was);
        assert_eq!(fields(&m), ["machine"]);
        assert_eq!(m[0].snapshot, NOT_RECORDED);

        // And one from later is kept, and not a difference.
        let mut v = serde_json::to_value(&was).unwrap();
        v["gic"] = json!(3);
        let newer: Compat = serde_json::from_value(v.clone()).unwrap();
        assert!(compare(&newer, &was).is_empty());
        assert_eq!(serde_json::to_value(&newer).unwrap(), v);
    }

    #[test]
    fn memory_sizes() {
        for (text, mib) in [
            ("4096", 4096),
            ("4G", 4096),
            ("4g", 4096),
            ("4096M", 4096),
            ("1T", 1 << 20),
            ("2097152k", 2048),
        ] {
            assert_eq!(parse_memory(text).unwrap(), (mib, vec![]), "{text}");
        }
        assert_eq!(
            parse_memory("size=1G,slots=2,maxmem=2G").unwrap(),
            (1024, vec!["maxmem=2G".to_string(), "slots=2".into()])
        );
        for bad in ["", "G", "4X", "1.5G", "1023k", "-1"] {
            assert!(parse_memory(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn base_images() {
        let c = Checkout::new();
        let plan = c.plan(&[]);
        let was = base_of(&plan, Some("b1")).unwrap();
        assert_eq!(was.disks.len(), 2);
        let now = |id| base_now(&plan, Some(id)).unwrap();
        assert_eq!(was.differences(&now("b1")), []);
        assert_eq!(fields(&was.differences(&now("b2"))), ["base.build_id"]);

        let rootfs = c.image("rootfs.img");
        let mtime = fs::metadata(&rootfs).unwrap().modified().unwrap();
        let set_time = |t: SystemTime| {
            File::options()
                .write(true)
                .open(&rootfs)
                .unwrap()
                .set_modified(t)
                .unwrap()
        };
        let differing = |b: &Base| -> Vec<String> {
            let m = was.differences(b);
            assert_eq!(fields(&m), ["base.rootfs"]);
            m[0].current.as_object().unwrap().keys().cloned().collect()
        };

        set_time(mtime + Duration::from_secs(1));
        assert_eq!(differing(&now("b1")), ["mtime_ns"]);
        assert!(describe(&was.differences(&now("b1"))).contains("mtime_ns"));

        // Booted, which rewrites the superblock, then given its old mtime.
        let bytes = fs::read(&rootfs).unwrap();
        let mut booted = bytes.clone();
        booted[1024 + 0x2c] ^= 1;
        fs::write(&rootfs, &booted).unwrap();
        set_time(mtime);
        assert_eq!(differing(&now("b1")), ["head_sha256"]);

        let mut grown = bytes.clone();
        grown.push(0);
        fs::write(&rootfs, &grown).unwrap();
        set_time(mtime);
        assert_eq!(differing(&now("b1")), ["size"]);

        fs::write(&rootfs, &bytes).unwrap();
        set_time(mtime);
        assert_eq!(was.differences(&now("b1")), []);

        // Gone, named by a report and an error when something is to be made.
        fs::rename(c.image("data.img"), c.image("elsewhere.img")).unwrap();
        let m = was.differences(&now("b1"));
        assert_eq!((fields(&m), &m[0].current), (vec!["base.data"], &Value::Null));
        assert_eq!(base_of(&plan, None).unwrap_err().code, "io_error");

        // Configured under another path, or with a disk more than there was.
        let mut other = was.clone();
        other.disks[1].path = c.image("elsewhere.img");
        other.disks.push(BaseDisk {
            role: "sd".into(),
            ..BaseDisk::default()
        });
        let m = was.differences(&other);
        assert_eq!(fields(&m), ["base.data", "base.sd"]);
        assert_eq!(m[0].snapshot.as_object().unwrap().len(), 1);
        assert_eq!(m[1].snapshot, Value::Null);
    }

    #[test]
    fn refusals_name_the_first_field_and_both_values() {
        let c = Checkout::new();
        let was = compat(&c, &[]);
        let m = compare(&was, &compat(&c, &[("MEM", "2048"), ("SCREEN", "800x600")]));
        let e = incompatible("booted", &m, &json!({ "display": "vnc" }));
        assert_eq!(
            (e.code.as_str(), e.status),
            ("snapshot_incompatible", crate::Status::Conflict)
        );
        assert!(
            e.message
                .contains("memory_mib was 4096, is 2048; also different: devices"),
            "{e}"
        );
        let d = e.details.unwrap();
        assert_eq!(d["mismatches"][1]["field"], "devices");
        assert_eq!(d["launched_with"]["display"], "vnc");
        // Of two device lists, only what is not the same in both.
        let text = m[1].to_string();
        assert!(
            text.contains("xres=1280") && text.contains("xres=800") && !text.contains("usb-ehci"),
            "{text}"
        );
        assert_eq!(base_changed("work", &m).code, "base_changed");
    }
}
