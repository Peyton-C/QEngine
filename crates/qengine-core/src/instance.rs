//! Instances under build/instances, inspected read-only.
//!
//! Inspection opens files for reading and stats them, and runs nothing but the
//! QEMU help queries the launcher itself makes. It never creates the instance
//! directory, the lock file or anything else.

use crate::envfile::{EnvFile, SyntaxError};
use crate::error::{Error, Result};
use crate::host::Host;
use crate::launch::{self, LaunchPlan, LaunchRequest, Note, SnapshotSupport, Source, Sourced};
use crate::registry::{Family, Product, Registry};
use crate::store;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// A QEngine checkout, or a directory laid out like one on an execution host.
#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
}

impl Repo {
    /// The first directory upwards from `start` holding scripts/qemu/run_instance.sh.
    pub fn find(start: &Path) -> Option<Repo> {
        start
            .ancestors()
            .find(|d| d.join("scripts/qemu/run_instance.sh").is_file())
            .map(|d| Repo { root: d.to_path_buf() })
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.root.join("build/instances")
    }

    pub fn run_instance(&self) -> PathBuf {
        self.root.join("scripts/qemu/run_instance.sh")
    }

    pub fn instance_dir(&self, name: &str) -> Result<PathBuf> {
        check_name(name)?;
        Ok(self.instances_dir().join(name))
    }
}

/// The rule new_instance.sh enforces, plus the two names that would leave the
/// instances directory.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || name.contains('\0') {
        return Err(Error::invalid(
            "invalid_instance_name",
            format!("'{name}' is not an instance name; names are non-empty and contain no slash"),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Everything the launcher needs is present and consistent.
    Ready,
    /// A build did not finish, or an image or kernel is missing.
    Incomplete,
    /// The configuration cannot launch as written.
    Invalid,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyReport {
    pub key: String,
    pub value: Option<String>,
    pub exported: bool,
    pub line: usize,
    /// launch, record, legacy, session, reserved or unknown.
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProductReport {
    pub code: Option<String>,
    /// instance when PRODUCT_CODE is recorded, builder_default otherwise.
    pub source: &'static str,
    /// The code the builder picks when none is recorded, before any it reads
    /// from the rootfs itself.
    pub builder_default: Option<String>,
    pub registry: Option<Product>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FirmwareRecord {
    pub recorded: Option<String>,
    /// A relative path is taken from the checkout's root, where new_instance.sh
    /// is run from. Provenance only; nothing reads the image after the build.
    pub resolved: Option<PathBuf>,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildRecord {
    pub rootfs_complete: bool,
    pub montero: Option<Sourced<String>>,
    pub audio_card_name: Option<String>,
    /// The build plan instance.env records: profile, MONTERO and where it came
    /// from, the target's Qt and Engine release, mods and overlay.
    pub plan: Value,
    /// build-info.json beside instance.env, the build's identity as it was
    /// built, or unknown for instances built before it existed. Never worked
    /// out from the checkout qengine runs from.
    pub build_info: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceReport {
    pub name: String,
    pub directory: PathBuf,
    pub state: State,
    /// No problem at all, including the host's: QEMU and e2fsprogs present.
    pub launchable_here: bool,
    pub device: Option<String>,
    pub arch: Option<String>,
    pub product: ProductReport,
    pub family: Option<Family>,
    pub firmware: FirmwareRecord,
    pub build: BuildRecord,
    pub config: Vec<KeyReport>,
    pub duplicate_keys: Vec<String>,
    pub launch: LaunchPlan,
    /// For the launch above: another display or accelerator can change it.
    pub snapshot_support: SnapshotSupport,
    pub warnings: Vec<Note>,
    pub problems: Vec<Note>,
}

/// Launch problems that are about this host, or about the overlays this launch
/// asks for, rather than the instance.
const HOST_PROBLEMS: &[&str] = &[
    "qemu_not_found",
    "qemu_not_executable",
    "dumpe2fs_missing",
    "overlay_missing",
];
const INCOMPLETE_PROBLEMS: &[&str] = &[
    "build_unfinished",
    "image_missing",
    "kernel_missing",
    "root_uuid_unreadable",
    "rootfs_incomplete",
];

fn key_kind(key: &str) -> &'static str {
    if launch::is_reserved(key) {
        "reserved"
    } else if launch::SESSION_KEYS.contains(&key) {
        "session"
    } else if launch::LAUNCH_KEYS.contains(&key) || key == "VIRGL" {
        "launch"
    } else if launch::is_record_key(key) {
        "record"
    } else if launch::LEGACY_KEYS.contains(&key) {
        "legacy"
    } else {
        "unknown"
    }
}

fn syntax_error(path: &Path, errors: Vec<SyntaxError>) -> Error {
    let first = &errors[0];
    Error::invalid(
        "instance_env_unsupported",
        format!(
            "{}:{}:{}: {} (read as data, never run; {} line{} rejected)",
            path.display(),
            first.line,
            first.column,
            first.message,
            errors.len(),
            if errors.len() == 1 { "" } else { "s" }
        ),
    )
    .with_details(json!({ "path": path, "errors": errors }))
}

pub fn read_env(path: &Path) -> Result<EnvFile> {
    let bytes = std::fs::read(path).map_err(|e| Error::io("reading", path, e))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::invalid("instance_env_unsupported", format!("{} is not UTF-8", path.display())))?;
    EnvFile::parse(&text).map_err(|errors| syntax_error(path, errors))
}

pub fn inspect(
    repo: &Repo,
    registry: &Registry,
    name: &str,
    req: &LaunchRequest,
    host: &dyn Host,
) -> Result<InstanceReport> {
    let dir = repo.instance_dir(name)?;
    if !dir.is_dir() {
        return Err(Error::invalid(
            "instance_not_found",
            format!("no instance named {name} in {}", repo.instances_dir().display()),
        )
        .with_details(json!({ "directory": dir })));
    }
    let env_path = dir.join("instance.env");
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    let file = if env_path.is_file() {
        read_env(&env_path)?
    } else {
        problems.push(Note {
            code: "no_instance_env",
            message: format!(
                "{} not found; the build did not finish, rerun new_instance.sh",
                env_path.display()
            ),
        });
        EnvFile::default()
    };

    let plan = launch::resolve(&file, req, host);
    let get = |k: &str| file.get(k).filter(|v| !v.is_empty()).map(str::to_string);
    let device = get("DEVICE");
    let arch = get("ARCH");
    let family = match (&device, &arch) {
        (Some(d), Some(a)) => registry.family(d, a).cloned(),
        _ => None,
    };
    if let (Some(d), Some(a), None) = (&device, &arch, &family) {
        warnings.push(Note {
            code: "untried_family",
            message: format!("{d} on {a} has no row in the family registry"),
        });
    }
    if env_path.is_file() && arch.is_none() {
        warnings.push(Note {
            code: "arch_unrecorded",
            message: format!("ARCH is not recorded; the launcher assumes {}", plan.arch.value),
        });
    }

    let code = get("PRODUCT_CODE");
    let product = ProductReport {
        source: if code.is_some() { "instance" } else { "builder_default" },
        builder_default: family.as_ref().map(|f| f.default_product.clone()),
        registry: code
            .as_deref()
            .or(family.as_ref().map(|f| f.default_product.as_str()))
            .and_then(|c| registry.product(c))
            .cloned(),
        code: code.clone(),
    };
    if let Some(c) = &code {
        match registry.product(c) {
            None => warnings.push(Note {
                code: "unknown_product",
                message: format!("PRODUCT_CODE={c} is not in the product registry"),
            }),
            Some(p) => {
                if device.as_deref().is_some_and(|d| d != p.family) || arch.as_deref().is_some_and(|a| a != p.arch) {
                    warnings.push(Note {
                        code: "product_family_mismatch",
                        message: format!(
                            "{c} is {} on {} in the registry, this instance is {} on {}",
                            p.family,
                            p.arch,
                            device.as_deref().unwrap_or("?"),
                            arch.as_deref().unwrap_or("?")
                        ),
                    });
                }
            }
        }
    }
    if let Some(p) = &product.registry
        && p.displays > plan.display.outputs.value
    {
        warnings.push(Note {
            code: "outputs_below_displays",
            message: format!(
                "{} drives {} screens and this instance gives QEMU {}; set GPU_MAX_OUTPUTS={} in instance.env",
                p.code, p.displays, plan.display.outputs.value, p.displays
            ),
        });
    }
    if let (Some(f), true) = (&family, plan.disks.iter().all(|d| d.role != "sd"))
        && f.extra_disk.is_some()
        && product.code.as_deref() != Some("LDMF")
    {
        warnings.push(Note {
            code: "extra_disk_missing",
            message: format!("{} expects a third disk and SD_IMG is empty", f.family),
        });
    }

    let recorded = file.get("FIRMWARE_IMG").filter(|v| !v.is_empty()).map(str::to_string);
    let resolved = recorded.as_ref().map(|r| {
        let p = PathBuf::from(r);
        if p.is_absolute() { p } else { repo.root.join(p) }
    });
    let firmware = FirmwareRecord {
        exists: resolved.as_ref().is_some_and(|p| p.is_file()),
        recorded,
        resolved,
    };

    let rootfs_complete = dir.join(".rootfs.complete").exists();
    if env_path.is_file() && !rootfs_complete {
        problems.push(Note {
            code: "rootfs_incomplete",
            message:
                "no .rootfs.complete marker; the last rootfs build did not finish and new_instance.sh will rebuild it"
                    .into(),
        });
    }
    // new_instance.sh writes .build before it replaces anything in the instance
    // and removes it with the new instance.env, so its presence means a build
    // stopped partway through, or is replacing files right now.
    if let Ok(marker) = std::fs::read_to_string(dir.join(".build")) {
        let id = marker
            .lines()
            .find_map(|l| l.strip_prefix("BUILD_ID="))
            .unwrap_or("unknown")
            .to_string();
        problems.push(Note {
            code: "build_unfinished",
            message: if id == crate::remote::push::MARK {
                "a push started replacing this instance's files and did not finish; push it again".into()
            } else {
                format!("build {id} started replacing this instance's files and did not finish; build it again")
            },
        });
    }
    let build_info = crate::identity::read_instance_manifest(&dir);
    let build = BuildRecord {
        rootfs_complete,
        montero: file.get("MONTERO").map(|v| Sourced {
            value: v.to_string(),
            source: Source::Instance,
        }),
        audio_card_name: get("AUDIO_CARD_NAME"),
        plan: {
            let mut plan = crate::profile::report(&file, crate::profile::Origin::Instance);
            // instance.env records each feature's state; why one is off is in
            // the build's manifest.
            if let Some(m) = crate::identity::manifest_of(&build_info) {
                for f in plan["features"].as_array_mut().into_iter().flatten() {
                    let why = &m["features"][f["feature"].as_str().unwrap_or("")]["reason"];
                    if f["reason"].is_null() && why.is_string() {
                        f["reason"] = why.clone();
                    }
                }
            }
            plan
        },
        build_info,
    };

    let config = file
        .assignments
        .iter()
        .map(|a| KeyReport {
            key: a.key.clone(),
            value: a.value.clone(),
            exported: a.exported,
            line: a.line,
            kind: key_kind(&a.key),
        })
        .collect();
    let duplicate_keys: Vec<String> = file.duplicates().into_iter().map(str::to_string).collect();
    for k in &duplicate_keys {
        warnings.push(Note {
            code: "duplicate_key",
            message: format!("{k} is assigned more than once; the last value wins"),
        });
    }

    let all: Vec<&Note> = problems.iter().chain(plan.problems.iter()).collect();
    // Without instance.env every launch problem follows from the unfinished build.
    let state = if !env_path.is_file() {
        State::Incomplete
    } else if all.iter().any(|n| {
        !HOST_PROBLEMS.contains(&n.code) && !INCOMPLETE_PROBLEMS.contains(&n.code) && n.code != "no_instance_env"
    }) {
        State::Invalid
    } else if all.iter().any(|n| !HOST_PROBLEMS.contains(&n.code)) {
        State::Incomplete
    } else {
        State::Ready
    };
    let launchable_here = all.is_empty();

    Ok(InstanceReport {
        name: name.to_string(),
        directory: dir,
        state,
        launchable_here,
        device,
        arch,
        product,
        family,
        firmware,
        build,
        config,
        duplicate_keys,
        snapshot_support: launch::snapshot_support(&plan, code.as_deref()),
        launch: plan,
        warnings,
        problems,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ListEntry {
    pub name: String,
    pub state: Option<State>,
    pub device: Option<String>,
    pub arch: Option<String>,
    pub product_code: Option<String>,
    pub display_mode: Option<String>,
    pub ssh_port: Option<u16>,
    pub vnc_port: Option<u16>,
    pub engine_vnc_port: Option<u16>,
    /// Set instead of the fields above when instance.env cannot be read.
    pub error: Option<Error>,
}

pub fn names(repo: &Repo) -> Result<Vec<String>> {
    let dir = repo.instances_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("listing", &dir, e)),
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    Ok(names)
}

pub fn list(
    repo: &Repo,
    registry: &Registry,
    req: &LaunchRequest,
    host: &dyn Host,
) -> Result<(Vec<ListEntry>, Vec<Note>)> {
    let mut out = Vec::new();
    for name in names(repo)? {
        match inspect(repo, registry, &name, req, host) {
            Ok(r) => {
                let port_of = |kind: &str| r.launch.listeners.iter().find(|l| l.kind == kind).and_then(|l| l.port);
                out.push(ListEntry {
                    state: Some(r.state),
                    device: r.device.clone(),
                    arch: r.arch.clone(),
                    product_code: r.product.code.clone(),
                    display_mode: Some(r.launch.display.mode.clone()),
                    ssh_port: port_of("ssh"),
                    vnc_port: port_of("qemu_vnc"),
                    engine_vnc_port: port_of("engine_vnc"),
                    error: None,
                    name,
                });
            }
            Err(e) => out.push(ListEntry {
                name,
                state: Some(State::Invalid),
                device: None,
                arch: None,
                product_code: None,
                display_mode: None,
                ssh_port: None,
                vnc_port: None,
                engine_vnc_port: None,
                error: Some(e),
            }),
        }
    }
    // Ports come from a checksum of the name, so two names can collide.
    let mut notes = Vec::new();
    for (i, a) in out.iter().enumerate() {
        for b in &out[i + 1..] {
            for (label, pa, pb) in [
                ("SSH", a.ssh_port, b.ssh_port),
                ("VNC", a.vnc_port, b.vnc_port),
                ("Engine VNC", a.engine_vnc_port, b.engine_vnc_port),
            ] {
                if let Some(port) = pa
                    && pa == pb
                {
                    notes.push(Note {
                        code: "port_collision",
                        message: format!(
                            "{} and {} both use {label} port {port}; they cannot run at once",
                            a.name, b.name
                        ),
                    });
                }
            }
        }
    }
    Ok((out, notes))
}

/// Removes an instance's directory and everything in it, its data disk
/// included, under the instance's lock, so nothing that is using it, a
/// session, a build or run_instance.sh, can lose it underneath. The directory
/// is first renamed aside while the lock is held, so a start racing this one
/// finds no instance rather than half of one. An instance directory that is a
/// link is refused: following it would delete what it points at, and removing
/// it alone is better done by hand. Build records and finished sessions that
/// name the instance are left to their own prune.
pub fn remove(repo: &Repo, name: &str, remove_dependents: bool) -> Result<Value> {
    let dir = repo.instance_dir(name)?;
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::invalid(
                "instance_not_found",
                format!("no instance named {name} in {}", repo.instances_dir().display()),
            )
            .with_details(json!({ "directory": dir })));
        }
        Err(e) => return Err(Error::io("reading", &dir, e)),
    };
    if !meta.is_dir() {
        return Err(Error::invalid(
            "instance_not_directory",
            format!(
                "{} is not a directory{}; remove it by hand",
                dir.display(),
                if meta.file_type().is_symlink() {
                    " but a link"
                } else {
                    ""
                }
            ),
        ));
    }
    // The lock is opened by path, so a link there would lock whatever it
    // names.
    if std::fs::symlink_metadata(dir.join(".run.lock")).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::invalid(
            "instance_not_directory",
            format!(
                "{} is a link; remove the instance by hand",
                dir.join(".run.lock").display()
            ),
        ));
    }
    let lock = crate::session::InstanceLock::acquire(&dir, crate::restore::LockMode::Exclusive).map_err(|e| {
        if e.code != "instance_busy" {
            return e;
        }
        let sessions = crate::session::active_for(&crate::session::state_root(repo), &dir);
        let builds = crate::build::active_for(repo, &dir);
        e.with_details(json!({ "sessions": sessions, "builds": builds }))
    })?;
    // Another remover may have taken this name's directory away, and a new
    // instance of the name been made, while this one waited to open the old
    // lock: that lock is no longer the instance's, and the directory there now
    // is not the one checked above.
    let same_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| {
        use std::os::unix::fs::MetadataExt;
        m.is_dir() && m.dev() == meta.dev() && m.ino() == meta.ino()
    });
    if !same_dir || !lock.is_current(&dir) {
        return Err(Error::conflict(
            "instance_busy",
            format!("{} changed while it was being locked; try again", dir.display()),
        ));
    }
    // Deleting through a mount point would delete what is mounted there.
    let mounts = mounts_under(&dir)?;
    if !mounts.is_empty() {
        return Err(Error::conflict(
            "instance_mounted",
            format!("{} has something mounted in it; unmount it first", dir.display()),
        )
        .with_details(json!({ "mounts": mounts })));
    }
    let dependents = store::dependents(repo, name, None)?;
    if !remove_dependents {
        dependents.refuse(name, "pass --remove-dependents to delete them with it")?;
    }
    let aside = repo
        .instances_dir()
        .join(format!(".{name}.removing.{}", crate::session::new_id()?));
    std::fs::rename(&dir, &aside).map_err(|e| Error::io("moving aside", &dir, e))?;
    // A mount made between the check and the rename moved with it.
    let late = mounts_under(&aside)?;
    if !late.is_empty() {
        let _ = std::fs::rename(&aside, &dir);
        return Err(Error::conflict(
            "instance_mounted",
            format!("{} has something mounted in it; unmount it first", dir.display()),
        )
        .with_details(json!({ "mounts": late })));
    }
    // The instance goes first: layers without one are clutter `layer remove`
    // still takes, while an instance that lost its layers and then could not
    // be removed has lost them for nothing. Nobody is on one, since that takes
    // the instance's lock.
    let removed = std::fs::remove_dir_all(&aside);
    let gone = dependents.remove(repo, name);
    drop(lock);
    removed.map_err(|e| Error::io("removing", &aside, e))?;
    gone?;
    Ok(json!({ "instance": name, "removed": dir, "dependents": dependents }))
}

/// Mount points at or below `dir`, from /proc/self/mountinfo. On Linux a
/// mountinfo that cannot be read fails the removal rather than passing as no
/// mounts. On macOS nothing QEngine runs mounts into an instance on the host.
fn mounts_under(dir: &Path) -> Result<Vec<String>> {
    let info = Path::new("/proc/self/mountinfo");
    let text = match std::fs::read_to_string(info) {
        Ok(t) => t,
        Err(_) if !cfg!(target_os = "linux") => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("reading", info, e)),
    };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    Ok(text
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(unescape_mountinfo)
        .filter(|m| Path::new(m).starts_with(&dir))
        .collect())
}

/// mountinfo writes space, tab, newline and backslash as octal escapes.
fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && (b'0'..=b'3').contains(&b[i + 1])
            && b[i + 2..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_escapes_are_read() {
        assert_eq!(unescape_mountinfo("/a\\040b\\011c\\134d"), "/a b\tc\\d");
        assert_eq!(unescape_mountinfo("/plain\\04"), "/plain\\04");
        // The root is a mount point above every instance, never below one.
        assert_eq!(unescape_mountinfo("/x\\777"), "/x\\777");
        let none = mounts_under(Path::new("/nonexistent/qengine/instance")).unwrap();
        assert!(!none.iter().any(|m| m == "/"));
    }
}
