//! Layers and snapshots on disk: their names, directories and locks, the
//! overlays in them and how those are copied.
//!
//! An entry is a directory under build/layers/INSTANCE or
//! build/snapshots/INSTANCE. It is locked by its maker from the first moment
//! it exists and renamed to its name once it is whole, and a removal renames
//! it away before deleting anything, so nobody sees half of one. What a killed
//! maker or remover leaves has a name with a dot in front and a lock nobody
//! holds, and sweep_partials takes it.
//!
//! Locks are taken in one order: instance, snapshot, start lock, layer or
//! copy, parent, record. The parent lock is the only one waited for here, and
//! nobody waits for another lock while holding it.

use crate::compat_record::{self, Base, Compat, Mismatch, Plan};
use crate::drive::{self, Fingerprint};
use crate::error::{Error, Result, Status};
use crate::host::{self, RealHost};
use crate::identity;
use crate::instance::{self, Repo};
use crate::launch::{self, LaunchRequest};
use crate::network;
use crate::restore::Baseline;
use crate::session::{self, Nic, Record, flock, new_id, private_dir, write_atomic};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Space left alone by a copy, for the logs and records written beside it.
pub const MARGIN: u64 = 64 << 20;

pub(crate) const LOCK_FILE: &str = ".lock";

/// How long an acquire tries again. A report asks whether an entry is locked by
/// holding a shared lock for an instant, and a child just forked holds every
/// descriptor until it execs, one with an exclusive lock included; neither is a
/// user.
const RETRY: Duration = Duration::from_millis(300);

// ---- names and directories -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    Layer,
    Snapshot,
}

impl What {
    pub fn word(self) -> &'static str {
        match self {
            What::Layer => "layer",
            What::Snapshot => "snapshot",
        }
    }

    /// layer_busy, snapshot_not_found and the like.
    fn code(self, suffix: &str) -> String {
        format!("{}_{suffix}", self.word())
    }

    /// The metadata file in an entry.
    pub(crate) fn file(self) -> &'static str {
        match self {
            What::Layer => "layer.json",
            What::Snapshot => "snapshot.json",
        }
    }
}

/// `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. The first character keeps every name
/// apart from the store's own dot entries and from an option.
pub fn check_name(what: What, name: &str) -> Result<()> {
    let ok = name.len() <= 64
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok {
        return Ok(());
    }
    Err(Error::invalid(
        "invalid_name",
        format!(
            "'{name}' is not a {} name; use 1 to 64 letters, digits, '.', '_' or '-', starting with a letter or digit",
            what.word()
        ),
    ))
}

/// build/layers or build/snapshots. Not configurable, so new_instance.sh
/// always finds what depends on the disks it is about to replace.
pub fn root(repo: &Repo, what: What) -> PathBuf {
    repo.root.join("build").join(match what {
        What::Layer => "layers",
        What::Snapshot => "snapshots",
    })
}

fn parent_dir(repo: &Repo, what: What, instance: &str) -> Result<PathBuf> {
    instance::check_name(instance)?;
    Ok(root(repo, what).join(instance))
}

/// Where an entry of this name is or would be. Both names are checked before
/// they become part of a path.
pub fn entry_dir(repo: &Repo, what: What, instance: &str, name: &str) -> Result<PathBuf> {
    check_name(what, name)?;
    Ok(parent_dir(repo, what, instance)?.join(name))
}

pub fn not_found(what: What, instance: &str, name: &str) -> Error {
    Error::invalid(
        &what.code("not_found"),
        format!("{instance} has no {} named {name}", what.word()),
    )
    .with_details(json!({ "instance": instance, "name": name }))
}

/// The names in a directory that are directories, sorted. Links do not count.
fn subdirs(dir: &Path) -> Vec<String> {
    names_in(dir, |t| t.is_dir())
}

fn names_in(dir: &Path, wanted: impl Fn(fs::FileType) -> bool) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(&wanted))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    out.sort();
    out
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| Error::io("syncing", dir, e))
}

fn make_private(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::io("creating", dir, e))
}

// ---- locks -----------------------------------------------------------------

/// The flock on a directory's `.lock`. It lasts as long as any copy of the
/// descriptor, so handing the descriptor to QEMU keeps the directory locked
/// for exactly as long as QEMU has its disks open.
#[derive(Debug)]
pub struct EntryLock {
    file: File,
}

fn open_lock(dir: &Path, create: bool) -> io::Result<File> {
    // std opens every file close-on-exec. A link in its place is refused,
    // never followed.
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK_FILE))
}

fn is_current(file: &File, dir: &Path) -> bool {
    let (Ok(held), Ok(now)) = (file.metadata(), fs::symlink_metadata(dir.join(LOCK_FILE))) else {
        return false;
    };
    now.file_type().is_file() && held.dev() == now.dev() && held.ino() == now.ino()
}

fn would_block(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EWOULDBLOCK)
}

fn mode_of(exclusive: bool) -> i32 {
    libc::LOCK_NB | if exclusive { libc::LOCK_EX } else { libc::LOCK_SH }
}

impl EntryLock {
    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn into_raw_fd(self) -> RawFd {
        self.file.into_raw_fd()
    }

    /// Whether this is still the lock of the directory at that path, not of
    /// an earlier one that was removed or renamed.
    pub fn is_current(&self, dir: &Path) -> bool {
        is_current(&self.file, dir)
    }

    /// Take over a lock whose descriptor was handed to this process, proving
    /// that it holds it. The mode has to be the one it was taken in: LOCK_EX
    /// on a shared lock would try to upgrade it, and LOCK_SH on an exclusive
    /// one quietly downgrades it.
    ///
    /// # Safety
    /// `fd` must be open and owned by nothing else in this process. It is
    /// closed with the lock.
    pub unsafe fn adopt(fd: RawFd, exclusive: bool, dir: &Path) -> Result<EntryLock> {
        // SAFETY: the caller owns fd.
        let file = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            File::from_raw_fd(fd)
        };
        if !is_current(&file, dir) || flock(&file, mode_of(exclusive)).is_err() {
            return Err(Error::conflict(
                "lock_not_held",
                format!("descriptor {fd} does not hold the lock of {}", dir.display()),
            ));
        }
        Ok(EntryLock { file })
    }
}

/// Lock a directory, a session's `disks/` included. `directory_not_found` when
/// it is not there or went away meanwhile, `directory_busy` when someone else
/// holds it, which it tries for a moment first.
pub fn lock_dir(dir: &Path, exclusive: bool) -> Result<EntryLock> {
    let gone = || Error::invalid("directory_not_found", format!("{} does not exist", dir.display()));
    let until = Instant::now() + RETRY;
    loop {
        // Made when missing: a directory put back from a backup may lack it,
        // and a removal has renamed the directory before it deletes the file.
        let file = match open_lock(dir, true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(gone()),
            Err(e) => return Err(Error::io("opening", &dir.join(LOCK_FILE), e)),
        };
        match flock(&file, mode_of(exclusive)) {
            Ok(()) if is_current(&file, dir) => return Ok(EntryLock { file }),
            Ok(()) => return Err(gone()),
            Err(e) if would_block(&e) && Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            Err(e) if would_block(&e) => {
                return Err(Error::conflict(
                    "directory_busy",
                    format!("{} is in use by another process", dir.display()),
                ));
            }
            Err(e) => return Err(Error::io("locking", &dir.join(LOCK_FILE), e)),
        }
    }
}

/// Make a directory that is locked before it has its name, so a sweep that
/// looks for unlocked ones never takes it in between. For a session's
/// `disks/`; entries go through Staging.
pub fn make_locked_dir(dir: &Path) -> Result<EntryLock> {
    let parent = dir.parent().unwrap_or(Path::new("."));
    let partial = parent.join(format!(".new-{}", new_id()?));
    make_private(&partial)?;
    let made = lock_dir(&partial, true).and_then(|lock| {
        fs::rename(&partial, dir).map_err(|e| Error::io("creating", dir, e))?;
        Ok(lock)
    });
    if made.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    made
}

/// Refuse an entry that is a link. Removing one would empty whatever it points
/// at, which is not QEngine's to delete.
fn not_linked(what: What, dir: &Path) -> Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink()) {
        return Err(Error::conflict(
            &what.code("unreadable"),
            format!(
                "{} is a link; put the {} itself back there, or remove the link",
                dir.display(),
                what.word()
            ),
        )
        .with_details(json!({ "path": dir })));
    }
    Ok(())
}

/// Lock an entry by name.
pub fn lock_entry(repo: &Repo, what: What, instance: &str, name: &str, exclusive: bool) -> Result<EntryLock> {
    let dir = entry_dir(repo, what, instance, name)?;
    not_linked(what, &dir)?;
    lock_dir(&dir, exclusive).map_err(|e| match e.code.as_str() {
        "directory_not_found" => not_found(what, instance, name),
        "directory_busy" => {
            let records = session::list_records(&session::state_root(repo));
            let sessions = users(repo, &records, what, instance, name);
            let by = if sessions.is_empty() {
                "another process".to_string()
            } else {
                format!("session {}", sessions.join(", "))
            };
            Error::conflict(
                &what.code("busy"),
                format!("{} {name} of {instance} is in use by {by}", what.word()),
            )
            .with_details(json!({ "instance": instance, "name": name, "sessions": sessions }))
        }
        _ => e,
    })
}

/// Whether anyone holds a directory exclusively. A shared lock is enough to
/// ask, and does not get in the way of another reader.
fn held(dir: &Path) -> bool {
    open_lock(dir, false).is_ok_and(|f| flock(&f, mode_of(false)).is_err_and(|e| would_block(&e)))
}

/// The lock on build/layers/INSTANCE itself, held while an entry appears, gets
/// its name or loses it.
fn lock_parent(parent: &Path) -> Result<File> {
    loop {
        let file = open_lock(parent, true).map_err(|e| Error::io("opening", &parent.join(LOCK_FILE), e))?;
        match flock(&file, libc::LOCK_EX) {
            Ok(()) if is_current(&file, parent) => return Ok(file),
            // The directory was replaced while this waited; lock the new one.
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::io("locking", &parent.join(LOCK_FILE), e)),
        }
    }
}

// ---- making, removing and sweeping -----------------------------------------

/// An entry being made. Removed when it is dropped without being published.
#[derive(Debug)]
pub struct Staging {
    pub dir: PathBuf,
    what: What,
    instance: String,
    /// None once published.
    lock: Option<EntryLock>,
}

impl Staging {
    pub fn new(repo: &Repo, what: What, instance: &str) -> Result<Staging> {
        let parent = parent_dir(repo, what, instance)?;
        private_dir(&root(repo, what))?;
        private_dir(&parent)?;
        let dir = parent.join(format!(".new-{}", new_id()?));
        // Under the parent lock until it has its own: a sweeper decides under
        // the same one, and would take a directory without a lock, or with one
        // not locked yet, for abandoned.
        let _parent = lock_parent(&parent)?;
        make_private(&dir)?;
        let lock = lock_dir(&dir, true).inspect_err(|_| {
            let _ = fs::remove_dir_all(&dir);
        })?;
        Ok(Staging {
            dir,
            what,
            instance: instance.to_string(),
            lock: Some(lock),
        })
    }

    pub fn lock(&self) -> &EntryLock {
        self.lock.as_ref().expect("locked until published")
    }

    /// Give the entry its name, keeping it locked. Refused, and the entry
    /// removed, when the name is taken.
    pub fn publish(self, name: &str) -> Result<(PathBuf, EntryLock)> {
        self.publish_if(name, || Ok(()))
    }

    /// The same, unless `still` says otherwise when nothing is left to wait for.
    pub fn publish_if(mut self, name: &str, still: impl FnOnce() -> Result<()>) -> Result<(PathBuf, EntryLock)> {
        check_name(self.what, name)?;
        let parent = self.dir.parent().expect("made under a parent").to_path_buf();
        let to = parent.join(name);
        sync_dir(&self.dir)?;
        let _parent = lock_parent(&parent)?;
        // Asked rather than left to rename, which replaces an empty directory.
        if fs::symlink_metadata(&to).is_ok() {
            return Err(Error::conflict(
                &self.what.code("exists"),
                format!("{} already has a {} named {name}", self.instance, self.what.word()),
            )
            .with_details(json!({ "instance": self.instance, "name": name })));
        }
        still()?;
        fs::rename(&self.dir, &to).map_err(|e| Error::io("publishing", &to, e))?;
        let lock = self.lock.take().expect("locked until published");
        sync_dir(&parent)?;
        Ok((to, lock))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let _ = delete_locked(&self.dir, lock);
        }
    }
}

/// Delete a directory held exclusively, its lock last: until then a sweeper
/// finds it locked, and after that there is nothing left to share.
pub fn delete_locked(dir: &Path, lock: EntryLock) -> Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink()) {
        return Err(Error::conflict(
            "directory_linked",
            format!("{} is a link, whose target is not deleted", dir.display()),
        ));
    }
    let ok = |r: io::Result<()>, path: &Path| match r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("removing", path, e)),
        _ => Ok(()),
    };
    for e in fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()) {
        if e.file_name() == LOCK_FILE {
            continue;
        }
        let path = e.path();
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        ok(
            if is_dir {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            },
            &path,
        )?;
    }
    ok(fs::remove_file(dir.join(LOCK_FILE)), dir)?;
    drop(lock);
    match fs::remove_dir(dir) {
        // Someone looked it up before it was renamed and has just made a new
        // lock file in it. Unlocked and under a dot name, the next sweep's.
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        r => ok(r, dir),
    }
}

/// Remove a layer or a snapshot that nobody uses. Neither takes the instance
/// lock nor needs the instance to exist. An unreadable entry goes the same way.
pub fn remove(repo: &Repo, what: What, instance: &str, name: &str) -> Result<Value> {
    let lock = lock_entry(repo, what, instance, name, true)?;
    remove_locked(repo, what, instance, name, lock)
}

/// remove() for a caller that already holds the entry exclusively, as the
/// supervisor does when a restore into a new layer failed. Asking for the lock
/// again would find it taken, by the caller itself.
pub fn remove_locked(repo: &Repo, what: What, instance: &str, name: &str, lock: EntryLock) -> Result<Value> {
    let dir = entry_dir(repo, what, instance, name)?;
    let parent = parent_dir(repo, what, instance)?;
    let gone = parent.join(format!(".gone-{}", new_id()?));
    {
        let _parent = lock_parent(&parent)?;
        if !lock.is_current(&dir) {
            return Err(not_found(what, instance, name));
        }
        fs::rename(&dir, &gone).map_err(|e| Error::io("removing", &dir, e))?;
    }
    let (freed, _) = usage(&gone);
    delete_locked(&gone, lock)?;
    sync_dir(&parent)?;
    Ok(json!({ "instance": instance, "name": name, "freed_bytes": freed }))
}

/// Remove what makers and removers that died left behind, of every instance.
/// Returns the directories removed.
pub fn sweep_partials(repo: &Repo) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for what in [What::Layer, What::Snapshot] {
        let root = root(repo, what);
        for instance in subdirs(&root) {
            let parent = root.join(instance);
            // Looked at first without the lock, which most sweeps then need not
            // take.
            if !partials(&parent).is_empty() {
                removed.extend(sweep(&parent));
            }
        }
    }
    removed
}

fn partials(parent: &Path) -> Vec<PathBuf> {
    subdirs(parent)
        .into_iter()
        .filter(|n| n.starts_with('.'))
        .map(|n| parent.join(n))
        .collect()
}

fn sweep(parent: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let mut abandoned = Vec::new();
    if let Ok(_parent) = lock_parent(parent) {
        for dir in partials(parent) {
            match open_lock(&dir, false) {
                // Killed before it made its lock, or after it deleted it.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if fs::remove_dir_all(&dir).is_ok() {
                        removed.push(dir);
                    }
                }
                Ok(file) if flock(&file, mode_of(true)).is_ok() && is_current(&file, &dir) => {
                    abandoned.push((dir, EntryLock { file }));
                }
                _ => {}
            }
        }
    }
    // Several GB can go here, under each one's own lock and not the parent's.
    for (dir, lock) in abandoned {
        if delete_locked(&dir, lock).is_ok() {
            removed.push(dir);
        }
    }
    removed
}

/// Layers and snapshots over an instance's disks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Dependents {
    pub layers: Vec<String>,
    pub snapshots: Vec<String>,
}

impl Dependents {
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty() && self.snapshots.is_empty()
    }

    /// Each as "layer a" or "snapshot b".
    pub fn names(&self) -> Vec<String> {
        let of = |word: &'static str, names: &[String]| -> Vec<String> {
            names.iter().map(|n| format!("{word} {n}")).collect()
        };
        [of("layer", &self.layers), of("snapshot", &self.snapshots)].concat()
    }

    /// dependents_exist when there are any, with what the caller can do.
    pub fn refuse(&self, instance: &str, what_to_do: &str) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        let list = |word: &str, names: &[String]| match names {
            [] => None,
            [one] => Some(format!("{word} {one}")),
            many => Some(format!("{word}s {}", many.join(", "))),
        };
        let have: Vec<String> = [list("layer", &self.layers), list("snapshot", &self.snapshots)]
            .into_iter()
            .flatten()
            .collect();
        Err(Error::conflict(
            "dependents_exist",
            format!("{instance} has {}; {what_to_do}", have.join(" and ")),
        )
        .with_details(json!({ "instance": instance, "layers": self.layers, "snapshots": self.snapshots })))
    }

    /// Delete them all, reporting the first that would not go.
    pub fn remove(&self, repo: &Repo, instance: &str) -> Result<()> {
        let mut first = Ok(());
        for (what, names) in [(What::Layer, &self.layers), (What::Snapshot, &self.snapshots)] {
            for n in names {
                if let Err(e) = remove(repo, what, instance, n) {
                    first = first.and(Err(e));
                }
            }
        }
        first
    }
}

/// The published entries of an instance. With a base, only those a write to its
/// images would cost something: not one whose own images have changed already,
/// nor one made over others. One that cannot be read counts, since nothing shows
/// that it is lost, and so does a link, which nothing else here follows. A
/// directory that cannot be read is an error, not an instance without any.
pub fn dependents(repo: &Repo, instance: &str, base: Option<&Base>) -> Result<Dependents> {
    let find = |what: What| -> Result<Vec<String>> {
        let parent = parent_dir(repo, what, instance)?;
        let failed = |e| Error::io("listing", &parent, e);
        let mut names = Vec::new();
        let Some(entries) = open_listing(&parent)? else {
            return Ok(names);
        };
        for e in entries {
            let e = e.map_err(failed)?;
            let t = e.file_type().map_err(failed)?;
            let name = e.file_name().to_string_lossy().into_owned();
            if (t.is_dir() || t.is_symlink()) && !name.starts_with('.') {
                names.push(name);
            }
        }
        names.sort();
        if let Some(base) = base {
            names.retain(|n| {
                let dir = parent.join(n);
                let made_over = match what {
                    What::Layer => LayerFile::read(&dir).map(|f| f.base),
                    What::Snapshot => SnapshotFile::read(&dir).map(|f| f.base),
                };
                made_over.map_or(true, |b| b.intact() && b.shares_a_disk(base))
            });
        }
        Ok(names)
    };
    Ok(Dependents {
        layers: find(What::Layer)?,
        snapshots: find(What::Snapshot)?,
    })
}

// ---- metadata --------------------------------------------------------------

const SCHEMA_VERSION: u32 = 1;

/// Of an entry whose guest is isolated or had host services. A qengine from
/// before there was a choice would give it the default network, so it must not
/// read it. Everything else stays at 1, for it to use.
const NETWORK_SCHEMA_VERSION: u32 = 2;

/// Of a snapshot whose guest had drives attached with `start --drive`. A qengine
/// from before those would resume it without them. It names its network too.
const DRIVES_SCHEMA_VERSION: u32 = 3;

type Extra = BTreeMap<String, Value>;

/// One overlay in an entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredDisk {
    pub role: String,
    /// The file's name in the entry's directory.
    pub file: String,
    pub virtual_size: u64,
    /// The file's length, of a snapshot, whose files never change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_bytes: Option<u64>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A drive of the user's that an entry's guest had, as `start --drive` attached
/// it. What the guest wrote to it is in the overlay of its role, which is among
/// the entry's disks, so that whatever checks, copies or cleans those cannot
/// leave it out. A read-only one has none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredDrive {
    pub serial: String,
    pub path: PathBuf,
    pub read_only: bool,
    /// The image under the overlay, or read directly, as it was.
    pub image: Fingerprint,
    #[serde(flatten)]
    pub extra: Extra,
}

impl StoredDrive {
    /// The image as it is now, opened and not locked. drive_missing when it is
    /// gone, drive_changed when it is another than was recorded.
    pub fn unchanged(&self, now: &Fingerprint, whose: &str) -> Result<()> {
        let differs = self.image.differences(&self.serial, now);
        if differs.is_empty() {
            return Ok(());
        }
        Err(Error::conflict(
            "drive_changed",
            format!(
                "{} is not what it was under {whose}: {}",
                self.path.display(),
                compat_record::describe(&differs)
            ),
        )
        .with_details(json!({ "path": self.path, "serial": self.serial, "mismatches": differs })))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerState {
    Ready,
    /// A restore into it has not reached its end. Also what a file that does
    /// not say is taken for.
    #[default]
    Restoring,
}

/// What a layer started from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerOrigin {
    /// new, or snapshot with the two fields below.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// The session that snapshot was made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl LayerOrigin {
    pub fn new_layer() -> LayerOrigin {
        LayerOrigin {
            kind: "new".into(),
            ..LayerOrigin::default()
        }
    }

    pub fn of_snapshot(snapshot: &str, session: &str) -> LayerOrigin {
        LayerOrigin {
            kind: "snapshot".into(),
            snapshot: Some(snapshot.into()),
            session: Some(session.into()),
            ..LayerOrigin::default()
        }
    }
}

/// layer.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerFile {
    pub schema: String,
    pub schema_version: u32,
    pub name: String,
    pub instance: String,
    pub state: LayerState,
    pub created_at: String,
    pub origin: LayerOrigin,
    pub base: Base,
    pub disks: Vec<StoredDisk>,
    /// Every drive a guest wrote to on this layer, attached now or not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drives: Vec<StoredDrive>,
    pub last_session: Option<String>,
    pub last_started_at: Option<String>,
    /// The mode of the last session on it, which the next one gets unless it
    /// asks for another. None from before there were two, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<network::Mode>,
    /// Fields a later qengine wrote, kept on rewrite.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for LayerFile {
    fn default() -> LayerFile {
        LayerFile {
            schema: "qengine.layer".into(),
            schema_version: SCHEMA_VERSION,
            name: String::new(),
            instance: String::new(),
            state: LayerState::default(),
            created_at: String::new(),
            origin: LayerOrigin::default(),
            base: Base::default(),
            disks: Vec::new(),
            drives: Vec::new(),
            last_session: None,
            last_started_at: None,
            network: None,
            extra: Extra::new(),
        }
    }
}

/// How the origin was launched, for whoever has to launch the same again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchedWith {
    pub display: Option<String>,
    pub gl: Option<bool>,
    pub profile: Option<String>,
    pub audio_backend: Option<String>,
    /// Launcher settings that came from the environment, MEM, CPU and the like.
    pub env: BTreeMap<String, String>,
    /// None from before there was a choice, which is the default network.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<network::Recorded>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotOrigin {
    pub session: String,
    pub layer: Option<String>,
    /// The snapshot that session was itself restored from.
    pub restored_from: Option<String>,
    pub launched_with: LaunchedWith,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Console {
    pub prompt_seen: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Timing {
    pub paused_ms: u64,
    pub save_ms: u64,
    pub copy_ms: u64,
    /// reflink or full.
    pub copy_method: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// snapshot.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotFile {
    pub schema: String,
    pub schema_version: u32,
    pub name: String,
    pub instance: String,
    pub created_at: String,
    /// The internal snapshot in every overlay that holds this one's state.
    pub tag: String,
    pub vm_state_bytes: u64,
    pub origin: SnapshotOrigin,
    /// MONTERO_SESSION as the saved guest has it.
    pub channel: String,
    pub console: Console,
    pub nic: Option<Nic>,
    pub base: Base,
    pub disks: Vec<StoredDisk>,
    /// The drives that were attached, in the order the guest has them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drives: Vec<StoredDrive>,
    pub compat: Compat,
    pub baseline: Option<Baseline>,
    pub baseline_problem: Option<String>,
    pub timing: Timing,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SnapshotFile {
    fn default() -> SnapshotFile {
        SnapshotFile {
            schema: "qengine.snapshot".into(),
            schema_version: SCHEMA_VERSION,
            name: String::new(),
            instance: String::new(),
            created_at: String::new(),
            tag: String::new(),
            vm_state_bytes: 0,
            origin: SnapshotOrigin::default(),
            channel: String::new(),
            console: Console::default(),
            nic: None,
            base: Base::default(),
            disks: Vec::new(),
            drives: Vec::new(),
            compat: Compat::default(),
            baseline: None,
            baseline_problem: None,
            timing: Timing::default(),
            extra: Extra::new(),
        }
    }
}

/// Read an entry's metadata, refusing what is not one or is of a version whose
/// meaning is not known here. layer_unreadable or snapshot_unreadable.
fn read_metadata<T: DeserializeOwned>(what: What, dir: &Path, schema: &str) -> Result<T> {
    let path = dir.join(what.file());
    let bad = |why: String| {
        Error::conflict(&what.code("unreadable"), format!("{}: {why}", path.display()))
            .with_details(json!({ "path": path }))
    };
    let v: Value = fs::read(&path)
        .map_err(|e| bad(e.to_string()))
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| bad(e.to_string())))?;
    if v["schema"] != schema {
        return Err(bad(format!("is not a {schema} file")));
    }
    let version = &v["schema_version"];
    let readable = [SCHEMA_VERSION, NETWORK_SCHEMA_VERSION, DRIVES_SCHEMA_VERSION];
    if !readable.iter().any(|v| *version == *v) {
        return Err(bad(format!(
            "has schema_version {version}, and this qengine reads {SCHEMA_VERSION} to {DRIVES_SCHEMA_VERSION}"
        )));
    }
    // Written for its network, so one that names none has lost it.
    let network = match what {
        What::Layer => &v["network"],
        What::Snapshot => &v["origin"]["launched_with"]["network"],
    };
    if *version != SCHEMA_VERSION && network.is_null() {
        return Err(bad("says that its network matters and not what it is".into()));
    }
    let drives = v["drives"].as_array().map_or(0, Vec::len);
    if *version == DRIVES_SCHEMA_VERSION && drives == 0 {
        return Err(bad("says that it had drives and not which".into()));
    }
    // These become paths in the entry's directory, and must stay there.
    for d in v["disks"].as_array().into_iter().flatten() {
        let file = d["file"].as_str().unwrap_or("");
        if file.is_empty() || file.starts_with('.') || file.contains('/') {
            return Err(bad(format!("names an overlay '{file}'")));
        }
    }
    serde_json::from_value(v).map_err(|e| bad(e.to_string()))
}

fn version(network_matters: bool) -> u32 {
    if network_matters {
        NETWORK_SCHEMA_VERSION
    } else {
        SCHEMA_VERSION
    }
}

fn write_metadata<T: Serialize>(what: What, dir: &Path, file: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(file).expect("metadata serializes");
    write_atomic(&dir.join(what.file()), &bytes)
}

/// Whether an entry lists the overlay that QEMU will be given for each of the
/// instance's disks and of the drives its guest wrote to.
fn lists_all(what: What, base: &Base, disks: &[StoredDisk], drives: &[StoredDrive]) -> Result<()> {
    let written = drives
        .iter()
        .filter(|d| !d.read_only)
        .map(|d| drive::role_of(&d.serial));
    for role in base.disks.iter().map(|b| b.role.clone()).chain(written) {
        let file = format!("{role}.qcow2");
        if !disks.iter().any(|d| d.role == role && d.file == file) {
            return Err(Error::conflict(
                &what.code("unreadable"),
                format!("{} lists no {file} for its {role}", what.file()),
            ));
        }
    }
    Ok(())
}

impl LayerFile {
    pub fn read(dir: &Path) -> Result<LayerFile> {
        read_metadata(What::Layer, dir, "qengine.layer")
    }

    /// Refuse one that leaves out an overlay. QEMU is given ROLE.qcow2 for each
    /// of the instance's disks, whether or not it is listed here, and what is
    /// not listed is not looked at first.
    pub fn whole(&self) -> Result<()> {
        lists_all(What::Layer, &self.base, &self.disks, &self.drives)
    }

    /// Whether a file says that its restore never finished, which is what lets
    /// another replace the layer. One that does not say is not taken for it.
    pub fn says_restoring(dir: &Path) -> Result<bool> {
        #[derive(Deserialize)]
        struct State {
            state: Option<LayerState>,
        }
        read_metadata::<State>(What::Layer, dir, "qengine.layer").map(|s| s.state == Some(LayerState::Restoring))
    }

    /// Replace it atomically and flush it. The caller holds the layer.
    pub fn write(&self, dir: &Path) -> Result<()> {
        let mut f = self.clone();
        f.schema_version = version(self.network == Some(network::Mode::Isolated));
        write_metadata(What::Layer, dir, &f)
    }
}

impl SnapshotFile {
    pub fn read(dir: &Path) -> Result<SnapshotFile> {
        read_metadata(What::Snapshot, dir, "qengine.snapshot")
    }

    /// Refuse one that leaves out an overlay, as for a layer.
    pub fn whole(&self) -> Result<()> {
        lists_all(What::Snapshot, &self.base, &self.disks, &self.drives)
    }

    pub fn write(&self, dir: &Path) -> Result<()> {
        let mut f = self.clone();
        f.schema_version = match self.drives.is_empty() {
            true => version(
                self.origin
                    .launched_with
                    .network
                    .as_ref()
                    .is_some_and(|n| !n.is_plain()),
            ),
            false => DRIVES_SCHEMA_VERSION,
        };
        write_metadata(What::Snapshot, dir, &f)
    }
}

// ---- overlays --------------------------------------------------------------

/// The qemu-img that belongs to the QEMU this launch runs: the one beside it,
/// else the one on PATH.
pub fn qemu_img(plan: &impl Plan) -> Result<PathBuf> {
    if let Ok(qemu) = plan.parts()?.qemu_binary() {
        // Through a link too, where a package manager links only QEMU itself.
        let real = qemu.canonicalize().unwrap_or_else(|_| qemu.clone());
        for p in [qemu, real] {
            let beside = p.with_file_name("qemu-img");
            if host::is_executable(&beside) {
                return Ok(beside);
            }
        }
    }
    host::which("qemu-img", std::env::var_os("PATH").as_ref()).ok_or_else(|| {
        Error::unsupported(
            "qemu_img_missing",
            "qemu-img was not found beside QEMU or on PATH; layers and snapshots need it",
        )
    })
}

fn run_img(qemu_img: &Path, args: &[&OsStr]) -> Result<Output> {
    Command::new(qemu_img)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io("running", qemu_img, e))
}

fn img_failed(what: &str, file: &Path, out: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last = stderr.lines().last().unwrap_or("no message").trim();
    Error::internal("qemu_img_failed", format!("{what} {} failed: {last}", file.display()))
        .with_details(json!({ "path": file, "exit_code": out.status.code() }))
}

/// Make an empty overlay over each of the plan's disks, ROLE.qcow2.
pub fn create_overlays(qemu_img: &Path, plan: &impl Plan, dir: &Path) -> Result<Vec<StoredDisk>> {
    plan.parts()?
        .disks()
        .iter()
        .map(|(role, base)| create_overlay(qemu_img, role, base, dir))
        .collect()
}

/// Make an empty overlay over one raw image, ROLE.qcow2 in `dir`.
pub fn create_overlay(qemu_img: &Path, role: &str, base: &Path, dir: &Path) -> Result<StoredDisk> {
    let dir = std::path::absolute(dir).map_err(|e| Error::io("resolving", dir, e))?;
    let name = format!("{role}.qcow2");
    let file = dir.join(&name);
    let args: Vec<&OsStr> = ["create", "-q", "-f", "qcow2", "-b"]
        .iter()
        .map(OsStr::new)
        .chain([base.as_os_str(), OsStr::new("-F"), OsStr::new("raw"), file.as_os_str()])
        .collect();
    let out = run_img(qemu_img, &args)?;
    if !out.status.success() {
        return Err(img_failed("creating", &file, &out));
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).map_err(|e| Error::io("securing", &file, e))?;
    Ok(StoredDisk {
        role: role.to_string(),
        file: name,
        virtual_size: header(&file)?.virtual_size,
        ..StoredDisk::default()
    })
}

// ---- drives ----------------------------------------------------------------

/// EXTRA_DRIVES for these, in this order, which is the order of the devices.
pub fn drives_env<'a>(drives: impl IntoIterator<Item = &'a StoredDrive>) -> String {
    let entry = |d: &StoredDrive| {
        let mode = if d.read_only { "ro" } else { "rw" };
        format!("{}:{mode}:{}", d.serial, d.path.display())
    };
    drives.into_iter().map(entry).collect::<Vec<_>>().join(" ")
}

/// Put a drive on a layer: an overlay for what the guest writes to it, unless it
/// has one already. Whether one was made. The caller holds the layer and the
/// image, and has seen `reopen_drive` pass.
pub fn add_drive(qemu_img: &Path, dir: &Path, drive: &StoredDrive) -> Result<bool> {
    let mut f = LayerFile::read(dir)?;
    if f.drives.iter().any(|d| d.serial == drive.serial) {
        return Ok(false);
    }
    let role = drive::role_of(&drive.serial);
    // qemu-img writes into what has the name already. The layer does not list
    // it, so it is what a crash left behind, or a link to somebody else's file.
    let stray = dir.join(format!("{role}.qcow2"));
    remove_if_there(&stray).map_err(|e| Error::io("removing", &stray, e))?;
    let disk = create_overlay(qemu_img, &role, &drive.path, dir)?;
    f.disks.retain(|d| d.role != role);
    f.disks.push(disk);
    f.drives.push(drive.clone());
    f.write(dir)?;
    Ok(true)
}

/// Refuse a drive that a layer cannot have as it is asked for: the one it holds
/// changes to is another now, or the same image has a second name.
pub fn reopen_drive(layer: &LayerFile, drive: &StoredDrive) -> Result<()> {
    let whose = format!("layer {}", layer.name);
    let refuse = |code: &str, message: String| {
        Err(Error::conflict(code, message).with_details(json!({ "path": drive.path, "layer": layer.name })))
    };
    if let Some(was) = layer.drives.iter().find(|d| d.serial == drive.serial) {
        was.unchanged(&drive.image, &whose)?;
        if drive.read_only {
            return refuse(
                "drive_in_layer",
                format!(
                    "{whose} holds what a guest wrote to {}, which a read-only drive would not show; use --drive",
                    drive.path.display()
                ),
            );
        }
        return Ok(());
    }
    let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let here = id(&drive.path);
    // By the file it is, and where the recorded path leads nowhere, by what was
    // in it: a renamed image would otherwise get a second, empty overlay.
    let same = |d: &&StoredDrive| match id(&d.path) {
        Some(i) => Some(i) == here,
        None => d.image.differences(&d.serial, &drive.image).is_empty(),
    };
    if let Some(was) = layer.drives.iter().find(same) {
        return refuse(
            "drive_in_layer",
            format!(
                "{whose} knows {} as {}; attach it under that path, or let go of it with `qengine layer drop-drive`",
                drive.path.display(),
                was.path.display()
            ),
        );
    }
    Ok(())
}

/// Let go of a drive and of what guests wrote to it on this layer. The caller
/// holds the layer.
pub fn drop_drive_locked(dir: &Path, serial: &str) -> Result<StoredDrive> {
    let mut f = LayerFile::read(dir)?;
    let Some(i) = f.drives.iter().position(|d| d.serial == serial) else {
        return Err(
            Error::invalid("drive_not_found", format!("layer {} has no drive {serial}", f.name))
                .with_details(json!({ "drives": f.drives })),
        );
    };
    let gone = f.drives.remove(i);
    let role = drive::role_of(serial);
    let files: Vec<String> = f
        .disks
        .iter()
        .filter(|d| d.role == role)
        .map(|d| d.file.clone())
        .collect();
    f.disks.retain(|d| d.role != role);
    // The record first: an overlay nothing names is only space, and a name
    // without its overlay would keep the layer from starting.
    f.write(dir)?;
    for name in files {
        remove_if_there(&dir.join(&name)).map_err(|e| Error::io("removing", &dir.join(&name), e))?;
    }
    Ok(gone)
}

pub fn drop_drive(repo: &Repo, instance: &str, name: &str, serial: &str) -> Result<Value> {
    if !drive::is_serial(serial) {
        return Err(Error::invalid(
            "invalid_arguments",
            format!("'{serial}' is not a drive's serial; `qengine layer inspect` lists them"),
        ));
    }
    let dir = published(repo, What::Layer, instance, name)?;
    // As a session on the layer holds it, since a rebuild moves the instance's
    // layers aside, and the next one of this name is not the one that was meant.
    // An instance that is gone has nothing that would.
    let of = repo.instance_dir(instance)?;
    let _instance = match of.is_dir() {
        true => Some(session::InstanceLock::acquire(&of, crate::restore::LockMode::Shared)?),
        false => None,
    };
    let _lock = lock_entry(repo, What::Layer, instance, name, true)?;
    let before = usage(&dir).0;
    let gone = drop_drive_locked(&dir, serial)?;
    Ok(json!({
        "instance": instance,
        "name": name,
        "serial": serial,
        "path": gone.path,
        "freed_bytes": before.saturating_sub(usage(&dir).0),
    }))
}

/// Layers and snapshots, of any instance in this checkout, that lie on this
/// image and that writing to it would cost. As instance/name. The caller holds
/// the image, so that none is made meanwhile. As for `dependents`, a directory
/// that cannot be read is an error, and a link counts as what it leads to.
pub fn drive_dependents(repo: &Repo, image: &drive::Image, now: &Fingerprint) -> Result<Dependents> {
    let find = |what: What| -> Result<Vec<String>> {
        let mut out = Vec::new();
        for (instance, parent) in listed(&root(repo, what))? {
            for (name, dir) in listed(&parent)? {
                if lies_on(&dir.join(what.file()), image, now) {
                    out.push(format!("{instance}/{name}"));
                }
            }
        }
        Ok(out)
    };
    Ok(Dependents {
        layers: find(What::Layer)?,
        snapshots: find(What::Snapshot)?,
    })
}

/// The directories in one and the links that lead to any, sorted, without those
/// that are being made or removed. A link that cannot be followed is an error:
/// it may lead to a disk that is not mounted now, and what is there is not gone.
fn listed(parent: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let Some(all) = open_listing(parent)? else {
        return Ok(out);
    };
    for e in all {
        let e = e.map_err(|e| Error::io("listing", parent, e))?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = e.path();
        match fs::metadata(&path) {
            Ok(m) if m.is_dir() => out.push((name, path)),
            Ok(_) => {}
            // Removed since it was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {}
            Err(e) => return Err(Error::io("following", &path, e)),
        }
    }
    out.sort();
    Ok(out)
}

/// What is in a directory of layers or snapshots, or none when there is no such
/// directory. One that is not there because a link on the way to it leads
/// nowhere is an error, for the same reason.
fn open_listing(parent: &Path) -> Result<Option<fs::ReadDir>> {
    match fs::read_dir(parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let away = |p: &Path| p.is_symlink() && !p.exists();
            match parent.ancestors().take(2).find(|p| away(p)) {
                Some(link) => Err(Error::io("following", link, e)),
                None => Ok(None),
            }
        }
        r => r.map(Some).map_err(|e| Error::io("listing", parent, e)),
    }
}

/// Whether an entry's metadata names this image as one of its drives. Read
/// apart from everything else in it, since a later qengine may have written it.
/// Of one that does not parse, whether its text has the image's name. One that
/// is there and cannot be read may name any image, so it counts.
fn lies_on(metadata: &Path, image: &drive::Image, now: &Fingerprint) -> bool {
    #[derive(Deserialize)]
    struct Only {
        #[serde(default)]
        drives: Vec<StoredDrive>,
    }
    let text = match fs::read(metadata) {
        Ok(text) => text,
        Err(e) => return e.kind() != io::ErrorKind::NotFound,
    };
    match serde_json::from_slice::<Only>(&text) {
        Ok(f) => f.drives.iter().any(|d| {
            let same = |f: &Fingerprint| d.image.differences(&d.serial, f).is_empty();
            // One whose image is another by now has nothing left to lose. A copy
            // may be written while the original is still there and as it was:
            // once it is not, the copy is what it can be put back from. One that
            // is mounted cannot be opened, and is as it was by its size and time.
            let there = |m: &fs::Metadata| match drive::open(&d.path, false).and_then(|mut i| i.fingerprint()) {
                Ok(f) => same(&f),
                Err(e) if e.code == "drive_mounted" => d.image.size_and_time_of(m),
                Err(_) => false,
            };
            same(now)
                && (d.path == image.path
                    || fs::metadata(&d.path)
                        .map_or(true, |m| (m.dev(), m.ino()) == (image.dev, image.ino) || !there(&m)))
        }),
        Err(_) => {
            let text = String::from_utf8_lossy(&text);
            text.contains(&image.serial) || text.contains(&*image.path.to_string_lossy())
        }
    }
}

/// What stands against using an entry's drives as they are now.
fn drive_problems(drives: &[StoredDrive], whose: &str) -> Vec<Value> {
    drives
        .iter()
        .filter_map(|d| {
            let now = drive::open(&d.path, false).and_then(|mut i| i.fingerprint());
            now.and_then(|now| d.unchanged(&now, whose))
                .err()
                .map(|e| problem(&e.code, e.message))
        })
        .collect()
}

/// How a finished overlay of a snapshot is recorded.
pub fn stored_disk(role: &str, file: &Path) -> Result<StoredDisk> {
    let m = fs::metadata(file).map_err(|e| Error::io("reading", file, e))?;
    Ok(StoredDisk {
        role: role.into(),
        file: file.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        virtual_size: header(file)?.virtual_size,
        file_bytes: Some(m.len()),
        ..StoredDisk::default()
    })
}

/// The fields of a qcow2 header read here, big-endian at fixed offsets.
struct Header {
    virtual_size: u64,
    snapshots: u32,
}

fn header(file: &Path) -> Result<Header> {
    let mut b = [0u8; 72];
    File::open(file)
        .and_then(|f| f.read_exact_at(&mut b, 0))
        .map_err(|e| Error::io("reading", file, e))?;
    if &b[..4] != b"QFI\xfb" {
        return Err(corrupt(file, "is not a qcow2 image"));
    }
    Ok(Header {
        virtual_size: u64::from_be_bytes(b[24..32].try_into().expect("eight bytes")),
        snapshots: u32::from_be_bytes(b[60..64].try_into().expect("four bytes")),
    })
}

fn corrupt(file: &Path, why: &str) -> Error {
    Error::conflict("overlay_corrupt", format!("{} {why}", file.display())).with_details(json!({ "path": file }))
}

/// The internal snapshots of an image no QEMU has open: name and state size.
fn internal_snapshots(qemu_img: &Path, file: &Path) -> Result<Vec<(String, u64)>> {
    let args = ["info", "--output=json", "-f", "qcow2"].map(OsStr::new);
    let out = run_img(qemu_img, &[&args[..], &[file.as_os_str()]].concat())?;
    let info: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if !out.status.success() || !info.is_object() {
        return Err(img_failed("reading", file, &out));
    }
    let list = info["snapshots"].as_array().cloned().unwrap_or_default();
    Ok(list
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap_or("").to_string(),
                s["vm-state-size"].as_u64().unwrap_or(0),
            )
        })
        .collect())
}

/// The size of the VM state saved under a tag, from the first overlay.
pub fn vm_state_bytes(qemu_img: &Path, file: &Path, tag: &str) -> Result<u64> {
    internal_snapshots(qemu_img, file)?
        .into_iter()
        .find(|(name, _)| name == tag)
        .map(|(_, size)| size)
        .ok_or_else(|| corrupt(file, &format!("has no snapshot {tag}")))
}

const NOT_ALONE: &str = "is a link or has another name as well, and a layer's overlay has to be its own";

/// Delete the internal snapshots in a layer's overlays and return how many
/// there were. A session killed while a snapshot was made leaves one behind,
/// with a guest's RAM in it, or with `repair` a half-written one that is not
/// listed and only leaked its clusters. The caller holds the layer.
///
/// Only the layer's own overlays, and none that is also something else's: a
/// link here to a snapshot's would have its state deleted, and be written to by
/// the session that follows.
pub fn drop_snapshots(qemu_img: &Path, dir: &Path, disks: &[StoredDisk], repair: bool) -> Result<usize> {
    let mut files = Vec::new();
    for d in disks {
        let file = dir.join(&d.file);
        let m = fs::symlink_metadata(&file).map_err(|e| Error::io("reading", &file, e))?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(corrupt(&file, NOT_ALONE));
        }
        files.push(file);
    }
    let mut dropped = 0;
    for file in files {
        // Counted from the header, so an ordinary start runs no qemu-img.
        let has_some = header(&file)?.snapshots > 0;
        if has_some {
            for (name, _) in internal_snapshots(qemu_img, &file)? {
                let args = [
                    OsStr::new("snapshot"),
                    OsStr::new("-d"),
                    OsStr::new(&name),
                    file.as_os_str(),
                ];
                let out = run_img(qemu_img, &args)?;
                if !out.status.success() {
                    return Err(img_failed("deleting a snapshot in", &file, &out));
                }
                dropped += 1;
            }
        }
        if has_some || repair {
            check(qemu_img, &file, true)?;
        }
    }
    Ok(dropped)
}

fn check(qemu_img: &Path, file: &Path, repair_leaks: bool) -> Result<()> {
    let mut args = ["check", "-q", "-f", "qcow2"].map(OsStr::new).to_vec();
    if repair_leaks {
        args.extend(["-r", "leaks"].map(OsStr::new));
    }
    args.push(file.as_os_str());
    let out = run_img(qemu_img, &args)?;
    match out.status.code() {
        // 3 is leaked clusters and nothing else, which cost only space.
        Some(0 | 3) => Ok(()),
        Some(2) => Err(corrupt(file, "is corrupt")),
        _ => Err(img_failed("checking", file, &out)),
    }
}

/// Check an overlay just copied: whole, and with exactly the tag a snapshot's
/// has to hold.
pub fn check_copy(qemu_img: &Path, file: &Path, tag: Option<&str>) -> Result<()> {
    check(qemu_img, file, false)?;
    if let Some(tag) = tag {
        let names: Vec<String> = internal_snapshots(qemu_img, file)?.into_iter().map(|s| s.0).collect();
        if names != [tag] {
            return Err(corrupt(
                file,
                &format!("holds the snapshots [{}] and not just {tag}", names.join(", ")),
            ));
        }
    }
    Ok(())
}

// ---- copying ---------------------------------------------------------------

/// Read and written at a time, and how often a stop is looked for.
const CHUNK: u64 = 1 << 20;

/// Written before it is flushed. An fsync cannot be interrupted, and one with
/// a gigabyte to write would hold a stop up for seconds. At 8 MiB a stopped
/// copy of a 1 GB snapshot ended within 40 ms on a SATA SSD, and the whole copy
/// was no slower than with 16.
const FLUSH_EVERY: u64 = 8 << 20;

pub const REFLINK: &str = "reflink";
pub const FULL: &str = "full";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyPlan {
    /// reflink, when the filesystem can share the data, or full.
    pub method: &'static str,
    /// What the copy will take, extra and margin included.
    pub needed_bytes: u64,
    /// What is free, less what other copies have still to write.
    pub available_bytes: u64,
    pub fits: bool,
}

impl CopyPlan {
    /// insufficient_space unless it fits.
    pub fn require(&self, to: &Path) -> Result<()> {
        if self.fits {
            Ok(())
        } else {
            Err(no_space(to, self.needed_bytes, self.available_bytes))
        }
    }
}

fn no_space(path: &Path, needed: u64, available: u64) -> Error {
    Error::conflict(
        "insufficient_space",
        format!(
            "{} needs {} MiB and has {} MiB",
            path.display(),
            needed.div_ceil(1 << 20),
            available >> 20
        ),
    )
    .with_details(json!({ "needed_bytes": needed, "available_bytes": available, "path": path }))
}

/// The directory itself or the first above it that exists. Space is asked
/// about before the destination is made.
fn existing(path: &Path) -> &Path {
    path.ancestors().find(|p| p.is_dir()).unwrap_or(Path::new("."))
}

/// 1.4 GiB and the like, for a person.
pub fn human_bytes(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < units.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[unit])
    }
}

/// Whether two paths are on one filesystem, and so share its free space.
pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    let device = |p: &Path| fs::metadata(existing(p)).ok().map(|m| m.dev());
    device(a).is_some() && device(a) == device(b)
}

/// Bytes this user can still write to the filesystem.
pub fn free_bytes(dir: &Path) -> Result<u64> {
    space(dir).map(|(free, _)| free)
}

/// Bytes this user can still write to the filesystem, and its size.
pub fn space(dir: &Path) -> Result<(u64, u64)> {
    let path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::invalid("invalid_path", format!("{} holds a NUL", dir.display())))?;
    // SAFETY: statvfs reads a NUL-terminated path and fills a caller-owned
    // struct.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut s) != 0 {
            return Err(Error::io("checking space in", dir, io::Error::last_os_error()));
        }
        // Narrower than u64 on macOS.
        #[allow(clippy::unnecessary_cast)]
        Ok((
            s.f_bavail as u64 * s.f_frsize as u64,
            s.f_blocks as u64 * s.f_frsize as u64,
        ))
    }
}

/// How `files` would be copied into `to`, and whether they fit there with
/// `extra_needed` more, beside the `reserved` bytes others are still writing.
pub fn plan_copy(files: &[PathBuf], to: &Path, extra_needed: u64, reserved: u64) -> Result<CopyPlan> {
    let dir = existing(to);
    let mut data = 0;
    for f in files {
        data += data_bytes(f).map_err(|e| Error::io("reading", f, e))?;
    }
    let from = files.first().and_then(|f| f.parent());
    let reflink = from.is_some_and(|from| has_reflink(from, dir));
    Ok(judge(reflink, data, extra_needed, free_bytes(dir)?, reserved))
}

fn judge(reflink: bool, data: u64, extra: u64, free: u64, reserved: u64) -> CopyPlan {
    let written = if reflink { 0 } else { data };
    let needed_bytes = written.saturating_add(extra).saturating_add(MARGIN);
    let available_bytes = free.saturating_sub(reserved);
    CopyPlan {
        method: if reflink { REFLINK } else { FULL },
        needed_bytes,
        available_bytes,
        fits: needed_bytes <= available_bytes,
    }
}

/// What live restores and snapshots being made will still take of the same
/// filesystem. Counted whole until each is done, since how far it got is not
/// recorded. Asked under the start lock, so two cannot both count on the same
/// free bytes.
pub fn reserved_bytes(state_root: &Path, to: &Path) -> u64 {
    let device = |p: &Path| fs::metadata(existing(p)).ok().map(|m| m.dev());
    let here = device(to);
    let mut records = session::list_records(state_root);
    records.retain(|r| (copying(r) || r.operation.is_some()) && !session::effective_state(r).terminal());
    let creates: u64 = records
        .iter()
        .filter_map(|r| Some((r.operation.as_ref()?, r.disks.as_ref()?.directory.as_ref()?)))
        .map(|(o, own)| {
            let copy = o
                .partial
                .as_ref()
                .filter(|p| device(p) == here)
                .map_or(0, |_| o.copy_bytes);
            copy + if device(own) == here { o.state_bytes } else { 0 }
        })
        .sum();
    let restores: u64 = records
        .iter()
        .filter(|r| copying(r))
        .filter(|r| {
            let into = r.disks.as_ref().and_then(|d| d.directory.as_deref());
            device(into.unwrap_or(&r.paths.dir)) == here
        })
        .filter_map(|r| r.restore.as_ref())
        .map(|r| r.space.needed_bytes)
        .sum();
    // Pushes to this host, which have no session: build/incoming beside
    // build/sessions.
    let pushes = state_root
        .parent()
        .filter(|b| device(b) == here)
        .map_or(0, crate::remote::push::reserved);
    creates + restores + pushes
}

/// Whether a session may still copy the snapshot, whose lock it holds until
/// then: its first copy, or another for an attempt it has left.
fn wants_snapshot(r: &Record) -> bool {
    let left = |v: &crate::restore::Restore| (v.attempts.len() as u32) < r.options.attempts.unwrap_or(1);
    copying(r) || (r.state == session::SessionState::Starting && r.restore.as_ref().is_some_and(left))
}

/// Whether a session's restore is still copying the snapshot, or about to.
fn copying(r: &Record) -> bool {
    r.restore
        .as_ref()
        .is_some_and(|v| v.phase.is_empty() || v.phase == "copying")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyDone {
    /// reflink when every file was, else full.
    pub method: &'static str,
    /// Data in the copies, holes not counted, whether written or shared.
    pub bytes: u64,
    pub ms: u64,
}

enum Stopped {
    Cancelled,
    Failed(PathBuf, io::Error),
}

/// Copy files into a private directory under their own names, holes and all,
/// flushed to disk. A file of the same name there is replaced, as a second
/// restore attempt replaces the first one's. On any error, `cancelled` too, no
/// copy is left. Codes: copy_failed, cancelled, insufficient_space.
pub fn copy_files(files: &[PathBuf], to: &Path, cancelled: &dyn Fn() -> bool) -> Result<CopyDone> {
    let started = Instant::now();
    let mut made = Vec::new();
    let copied = copy_all(files, to, cancelled, &mut made);
    if copied.is_err() {
        for f in &made {
            let _ = fs::remove_file(f);
        }
    }
    match copied {
        Ok((method, bytes)) => Ok(CopyDone {
            method,
            bytes,
            ms: started.elapsed().as_millis() as u64,
        }),
        Err(Stopped::Cancelled) => Err(Error::new(Status::Cancelled, "cancelled", "the copy was stopped")),
        Err(Stopped::Failed(_, e)) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) => {
            let needed = files.iter().filter_map(|f| data_bytes(f).ok()).sum();
            Err(no_space(to, needed, free_bytes(existing(to)).unwrap_or(0)))
        }
        Err(Stopped::Failed(path, e)) => Err(Error::internal(
            "copy_failed",
            format!("copying {} into {}: {e}", path.display(), to.display()),
        )
        .with_details(json!({ "path": path, "to": to, "os_error": e.to_string() }))),
    }
}

fn copy_all(
    files: &[PathBuf],
    to: &Path,
    cancelled: &dyn Fn() -> bool,
    made: &mut Vec<PathBuf>,
) -> std::result::Result<(&'static str, u64), Stopped> {
    let mut all_shared = !files.is_empty();
    let mut bytes = 0;
    for from in files {
        if cancelled() {
            return Err(Stopped::Cancelled);
        }
        let failed = |e: io::Error| Stopped::Failed(from.clone(), e);
        let name = from
            .file_name()
            .ok_or_else(|| failed(io::Error::other("not a file name")))?;
        let dst = to.join(name);
        let src = File::open(from).map_err(failed)?;
        let m = src.metadata().map_err(failed)?;
        if fs::symlink_metadata(&dst).is_ok_and(|d| d.dev() == m.dev() && d.ino() == m.ino()) {
            return Err(failed(io::Error::other("it would be copied onto itself")));
        }
        remove_if_there(&dst).map_err(failed)?;
        made.push(dst.clone());
        let copy = match clone_file(&src, &dst) {
            Ok(f) => f,
            // Another filesystem, or one that cannot share data. Whatever else
            // is wrong, the plain copy runs into it again and reports it.
            Err(_) => {
                all_shared = false;
                remove_if_there(&dst).map_err(failed)?;
                let f = create(&dst).map_err(failed)?;
                copy_data(&src, &f, m.len(), cancelled, &failed)?;
                f
            }
        };
        // A clone on macOS comes with its source's mode.
        copy.set_permissions(fs::Permissions::from_mode(0o600))
            .and_then(|_| copy.sync_all())
            .map_err(failed)?;
        bytes += data_in(&copy).map_err(failed)?;
    }
    if cancelled() {
        return Err(Stopped::Cancelled);
    }
    File::open(to)
        .and_then(|d| d.sync_all())
        .map_err(|e| Stopped::Failed(to.to_path_buf(), e))?;
    Ok((if all_shared { REFLINK } else { FULL }, bytes))
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn copy_data(
    src: &File,
    dst: &File,
    size: u64,
    cancelled: &dyn Fn() -> bool,
    failed: &dyn Fn(io::Error) -> Stopped,
) -> std::result::Result<(), Stopped> {
    dst.set_len(size).map_err(failed)?;
    let mut buf = vec![0u8; CHUNK as usize];
    let (mut at, mut unflushed) = (0, 0);
    while let Some((mut pos, end)) = next_data(src, at, size).map_err(failed)? {
        while pos < end {
            if cancelled() {
                return Err(Stopped::Cancelled);
            }
            let part = &mut buf[..CHUNK.min(end - pos) as usize];
            src.read_exact_at(part, pos)
                .and_then(|_| dst.write_all_at(part, pos))
                .map_err(failed)?;
            pos += part.len() as u64;
            unflushed += part.len() as u64;
            if unflushed >= FLUSH_EVERY {
                // Plain fsync, not std's, which on macOS also empties the
                // drive's own cache. The last one does that.
                // SAFETY: fsync on a descriptor `dst` owns.
                if unsafe { libc::fsync(dst.as_raw_fd()) } != 0 {
                    return Err(failed(io::Error::last_os_error()));
                }
                unflushed = 0;
            }
        }
        at = end;
    }
    Ok(())
}

/// The next run of data at or after `at`, None when only a hole is left. A
/// filesystem that cannot tell holes apart is all data.
fn next_data(file: &File, mut at: u64, size: u64) -> io::Result<Option<(u64, u64)>> {
    let seek = |from: u64, whence: i32| -> io::Result<u64> {
        // SAFETY: lseek on a descriptor `file` owns. Everything here reads and
        // writes at explicit offsets, so moving the cursor is harmless.
        let n = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, whence) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as u64)
        }
    };
    while at < size {
        match seek(at, libc::SEEK_HOLE) {
            Ok(hole) if hole > at => return Ok(Some((at, hole.min(size)))),
            Ok(_) => {}
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return Err(e),
            Err(_) => return Ok(Some((at, size))),
        }
        // Only asked from inside a hole. From inside data the answer should be
        // the same offset, and a system that skipped to the next run instead
        // would lose the first one without an error.
        match seek(at, libc::SEEK_DATA) {
            Ok(data) if data > at => at = data,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return Err(e),
            _ => return Ok(Some((at, size))),
        }
    }
    Ok(None)
}

fn data_in(file: &File) -> io::Result<u64> {
    let size = file.metadata()?.len();
    let (mut at, mut total) = (0, 0);
    while let Some((start, end)) = next_data(file, at, size)? {
        total += end - start;
        at = end;
    }
    Ok(total)
}

/// The bytes a full copy of a file writes. Not its allocated blocks, which a
/// compressing filesystem has fewer of.
fn data_bytes(path: &Path) -> io::Result<u64> {
    data_in(&File::open(path)?)
}

/// Whether files in one directory can be copied to another by sharing their
/// data. Tried with the smallest file there, since filesystems of one type
/// differ in it and nothing reports it.
pub fn has_reflink(from_dir: &Path, to_dir: &Path) -> bool {
    let sample = fs::read_dir(from_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()).map(|m| (m.len(), e.path())))
        .filter(|(len, _)| *len > 0)
        .min();
    sample
        .and_then(|(_, path)| File::open(path).ok())
        .is_some_and(|f| clone_probe(&f, to_dir))
}

#[cfg(target_os = "linux")]
fn ficlone(src: &File, dst: &File) -> io::Result<()> {
    // SAFETY: FICLONE takes a source descriptor and both are open.
    if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// A copy of `src` at `dst` that shares its data until either is written.
#[cfg(target_os = "linux")]
fn clone_file(src: &File, dst: &Path) -> io::Result<File> {
    let f = create(dst)?;
    ficlone(src, &f)?;
    Ok(f)
}

/// O_TMPFILE, so a probe killed halfway leaves nothing.
#[cfg(target_os = "linux")]
fn clone_probe(src: &File, dir: &Path) -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_TMPFILE)
        .open(dir)
        .is_ok_and(|f| ficlone(src, &f).is_ok())
}

/// Not tried: this has only been built and run on Linux.
#[cfg(target_os = "macos")]
fn clone_file(src: &File, dst: &Path) -> io::Result<File> {
    let path = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: an open descriptor and a NUL-terminated path. It makes the file
    // and refuses one that exists.
    if unsafe { libc::fclonefileat(src.as_raw_fd(), libc::AT_FDCWD, path.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The clone has the source's mode, which a snapshot's owner can read and
    // write.
    OpenOptions::new().read(true).write(true).open(dst)
}

#[cfg(target_os = "macos")]
fn clone_probe(src: &File, dir: &Path) -> bool {
    let Ok(id) = new_id() else { return false };
    let path = dir.join(format!(".reflink-{id}"));
    let cloned = clone_file(src, &path).is_ok();
    let _ = fs::remove_file(&path);
    cloned
}

// ---- reports ---------------------------------------------------------------

fn problem(code: &str, message: impl Into<String>) -> Value {
    json!({ "code": code, "message": message.into() })
}

/// Allocated and apparent size of everything in an entry.
fn usage(dir: &Path) -> (u64, u64) {
    let (mut allocated, mut apparent) = (0, 0);
    // A link takes nothing here, whatever it leads to.
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink()) {
        return (0, 0);
    }
    for m in fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.metadata().ok())
        .filter(|m| m.is_file())
    {
        allocated += m.blocks() * 512;
        apparent += m.len();
    }
    (allocated, apparent)
}

/// The live sessions that hold an entry, from their records: one on the layer,
/// or one that may still copy the snapshot.
fn users(repo: &Repo, records: &[Record], what: What, instance: &str, name: &str) -> Vec<String> {
    let here = repo.root.canonicalize().ok();
    records
        .iter()
        .filter(|r| r.instance == instance && r.repo_root.canonicalize().ok() == here)
        .filter(|r| match what {
            What::Layer => r.disks.as_ref().is_some_and(|d| d.layer.as_deref() == Some(name)),
            What::Snapshot => wants_snapshot(r) && r.restore.as_ref().is_some_and(|v| v.snapshot == name),
        })
        .filter(|r| !session::effective_state(r).terminal())
        .map(|r| r.id.clone())
        .collect()
}

/// The instance's disks as an ordinary start would find them now. Runs no
/// QEMU.
fn instance_base(repo: &Repo, instance: &str) -> Result<Base> {
    let dir = repo.instance_dir(instance)?;
    if !dir.is_dir() {
        return Err(Error::invalid(
            "instance_not_found",
            format!("the instance {instance} is gone"),
        ));
    }
    let env = instance::read_env(&dir.join("instance.env"))?;
    let request = LaunchRequest {
        repo_root: repo.root.clone(),
        caller_env: std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect(),
        ..LaunchRequest::default()
    };
    let plan = launch::resolve(&env, &request, &RealHost::new(false));
    let build = identity::read_instance_manifest(&dir);
    compat_record::base_now(&plan, build["build_id"].as_str())
}

/// What an entry's base is held against: what the disks are now, or why that
/// is not known.
fn base_problem(made_over: &Base, now: &Result<Base>) -> Option<Value> {
    match now {
        Err(e) => Some(problem(&e.code, e.message.clone())),
        Ok(now) => {
            let differences = made_over.differences(now);
            (!differences.is_empty()).then(|| problem("base_changed", compat_record::describe(&differences)))
        }
    }
}

/// An entry's own overlays, and for a snapshot whether they still are the
/// length they were made with.
fn overlay_problems(dir: &Path, disks: &[StoredDisk]) -> Vec<Value> {
    let mut out = Vec::new();
    for d in disks {
        match fs::symlink_metadata(dir.join(&d.file)) {
            Ok(m) if !m.is_file() => out.push(problem("overlay_missing", format!("{} is not a file", d.file))),
            Ok(m) => {
                if let Some(was) = d.file_bytes.filter(|n| *n != m.len()) {
                    out.push(problem(
                        "overlay_changed",
                        format!("{} was {was} bytes, is {}", d.file, m.len()),
                    ));
                }
            }
            Err(e) => out.push(problem("overlay_missing", format!("{}: {e}", d.file))),
        }
    }
    out
}

/// A report with everything the metadata says, or without it when that cannot
/// be read, and the fields every entry has.
fn report<T: Serialize>(instance: &str, dir: &Path, file: &Result<T>) -> serde_json::Map<String, Value> {
    let mut v = match file {
        Ok(f) => serde_json::to_value(f).expect("metadata serializes"),
        Err(_) => json!({}),
    };
    let (allocated, apparent) = usage(dir);
    let fields = json!({
        "instance": instance,
        "name": dir.file_name().unwrap_or_default().to_string_lossy(),
        "directory": dir,
        "size_bytes": allocated,
        "apparent_bytes": apparent,
    });
    let v = v.as_object_mut().expect("metadata is an object");
    v.extend(fields.as_object().expect("an object").clone());
    std::mem::take(v)
}

/// A name nothing here made, or metadata of another entry copied by hand.
fn name_problem(what: What, dir: &Path, recorded: Option<&str>) -> Option<Value> {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    if let Err(e) = check_name(what, &name) {
        return Some(problem(&e.code, e.message));
    }
    recorded.filter(|r| *r != name).map(|r| {
        problem(
            &what.code("unreadable"),
            format!("{} is that of {r}, not {name}", what.file()),
        )
    })
}

fn layer_value(repo: &Repo, instance: &str, dir: &Path, records: &[Record], now: &Result<Base>) -> Value {
    let linked = not_linked(What::Layer, dir);
    let file = linked.clone().and_then(|()| LayerFile::read(dir));
    let mut v = report(instance, dir, &file);
    let name = v["name"].as_str().unwrap_or("").to_string();
    let user = users(repo, records, What::Layer, instance, &name).into_iter().next();
    // Asked of the lock only when no record explains it: a QEMU whose
    // supervisor died before recording it, or a session of another container
    // on this checkout.
    let locked = user.is_some() || linked.is_ok() && held(dir);
    let mut problems = Vec::new();
    match &file {
        Err(e) => problems.push(problem(&e.code, e.message.clone())),
        Ok(f) => {
            problems.extend(name_problem(What::Layer, dir, Some(&f.name)));
            match f.state {
                LayerState::Ready => {
                    problems.extend(f.whole().err().map(|e| problem(&e.code, e.message)));
                    problems.extend(overlay_problems(dir, &f.disks));
                    let shared = |d: &&StoredDisk| {
                        fs::symlink_metadata(dir.join(&d.file)).is_ok_and(|m| m.is_file() && m.nlink() != 1)
                    };
                    let shared = f.disks.iter().filter(shared);
                    problems.extend(shared.map(|d| problem("overlay_corrupt", format!("{} {NOT_ALONE}", d.file))));
                }
                LayerState::Restoring if locked => {
                    problems.push(problem("layer_restoring", "a snapshot is being restored into it"));
                }
                LayerState::Restoring => {
                    v.insert("state".into(), json!("incomplete"));
                    problems.push(problem(
                        "layer_incomplete",
                        "a restore into it never finished; remove it or restore again",
                    ));
                }
            }
            problems.extend(base_problem(&f.base, now));
            // Not among the problems: the layer starts without them.
            v.insert(
                "drive_problems".into(),
                json!(drive_problems(&f.drives, &format!("layer {}", f.name))),
            );
        }
    }
    v.insert("in_use_by".into(), json!(user));
    v.insert("locked".into(), json!(locked));
    v.insert("usable".into(), json!(problems.is_empty()));
    v.insert("problems".into(), json!(problems));
    Value::Object(v)
}

/// The launch `snapshot inspect` holds a snapshot to.
pub struct Against<'a> {
    pub base: &'a Base,
    pub compat: &'a Compat,
    /// The options that launch was resolved with, echoed in the report.
    pub compared_with: Value,
}

fn snapshot_value(repo: &Repo, instance: &str, dir: &Path, now: &Result<Base>, against: Option<&Against>) -> Value {
    let file = not_linked(What::Snapshot, dir).and_then(|()| SnapshotFile::read(dir));
    let mut v = report(instance, dir, &file);
    let mut problems = Vec::new();
    let mut mismatches: Vec<Mismatch> = Vec::new();
    match &file {
        Err(e) => problems.push(problem(&e.code, e.message.clone())),
        Ok(f) => {
            problems.extend(name_problem(What::Snapshot, dir, Some(&f.name)));
            problems.extend(f.whole().err().map(|e| problem(&e.code, e.message)));
            problems.extend(overlay_problems(dir, &f.disks));
            problems.extend(base_problem(&f.base, now));
            problems.extend(drive_problems(&f.drives, &format!("snapshot {}", f.name)));
            if let Some(a) = against {
                mismatches = compat_record::compare(&f.compat, a.compat);
                if !mismatches.is_empty() {
                    problems.push(problem("snapshot_incompatible", compat_record::describe(&mismatches)));
                }
                mismatches.extend(f.base.differences(a.base));
            }
        }
    }
    v.insert(
        "checked".into(),
        json!(if against.is_some() { "full" } else { "cheap" }),
    );
    if let Some(a) = against {
        v.insert("compared_with".into(), a.compared_with.clone());
        v.insert("mismatches".into(), json!(mismatches));
        let to = session::state_root(repo);
        let files: Vec<PathBuf> = file.iter().flat_map(|f| &f.disks).map(|d| dir.join(&d.file)).collect();
        let copy = plan_copy(&files, &to, 0, reserved_bytes(&to, &to));
        // A file that is gone is among the problems already.
        let whole = !files.is_empty() && files.iter().all(|f| f.is_file());
        if whole && let Err(e) = copy.as_ref().map_err(Error::clone).and_then(|c| c.require(&to)) {
            problems.push(problem(&e.code, e.message));
        }
        v.insert("copy".into(), json!(copy.ok().filter(|_| !files.is_empty())));
    }
    v.insert("usable".into(), json!(problems.is_empty()));
    v.insert("problems".into(), json!(problems));
    Value::Object(v)
}

/// Every entry's directory by instance, one instance when it is named. Files
/// are left out; nothing here makes them.
fn entries(repo: &Repo, what: What, instance: Option<&str>) -> Result<Vec<(String, Vec<PathBuf>)>> {
    let instances = match instance {
        Some(i) => {
            instance::check_name(i)?;
            vec![i.to_string()]
        }
        None => subdirs(&root(repo, what)),
    };
    let mut out = Vec::new();
    for i in instances {
        let parent = parent_dir(repo, what, &i)?;
        // A link is no entry, and counts among the dependents all the same.
        let dirs: Vec<PathBuf> = names_in(&parent, |t| t.is_dir() || t.is_symlink())
            .into_iter()
            .filter(|n| !n.starts_with('.'))
            .map(|n| parent.join(n))
            .collect();
        if !dirs.is_empty() {
            out.push((i, dirs));
        }
    }
    Ok(out)
}

/// `layer list`: every layer of an instance, or of all. One that cannot be
/// read is in it, with the problem.
pub fn layer_reports(repo: &Repo, instance: Option<&str>) -> Result<Vec<Value>> {
    let records = session::list_records(&session::state_root(repo));
    let mut out = Vec::new();
    for (instance, dirs) in entries(repo, What::Layer, instance)? {
        let now = instance_base(repo, &instance);
        out.extend(dirs.iter().map(|d| layer_value(repo, &instance, d, &records, &now)));
    }
    Ok(out)
}

fn published(repo: &Repo, what: What, instance: &str, name: &str) -> Result<PathBuf> {
    let dir = entry_dir(repo, what, instance, name)?;
    not_linked(what, &dir)?;
    if !dir.is_dir() {
        return Err(not_found(what, instance, name));
    }
    Ok(dir)
}

pub fn layer_report(repo: &Repo, instance: &str, name: &str) -> Result<Value> {
    let dir = published(repo, What::Layer, instance, name)?;
    let records = session::list_records(&session::state_root(repo));
    Ok(layer_value(
        repo,
        instance,
        &dir,
        &records,
        &instance_base(repo, instance),
    ))
}

/// `snapshot list`, as layer_reports, each checked cheaply: the metadata, the
/// overlays' lengths and the base images.
pub fn snapshot_reports(repo: &Repo, instance: Option<&str>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for (instance, dirs) in entries(repo, What::Snapshot, instance)? {
        let now = instance_base(repo, &instance);
        out.extend(dirs.iter().map(|d| snapshot_value(repo, &instance, d, &now, None)));
    }
    Ok(out)
}

/// One snapshot, held against a whole launch when there is one.
pub fn snapshot_report(repo: &Repo, instance: &str, name: &str, against: Option<&Against>) -> Result<Value> {
    let dir = published(repo, What::Snapshot, instance, name)?;
    let now = match against {
        Some(a) => Ok(a.base.clone()),
        None => instance_base(repo, instance),
    };
    Ok(snapshot_value(repo, instance, &dir, &now, against))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat_record::testing::{Checkout, script};
    use crate::compat_record::{base_of, facts};
    use crate::process;
    use crate::restore::{DiskMode, Disks, Restore, Space};
    use crate::session::SessionState;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Publish an entry with real metadata and, for its overlays, any bytes.
    fn publish(c: &Checkout, what: What, name: &str) -> (PathBuf, EntryLock) {
        let staging = Staging::new(&c.repo, what, "i").unwrap();
        let plan = c.plan(&[]);
        let mut disks = Vec::new();
        for role in ["rootfs", "data"] {
            let file = format!("{role}.qcow2");
            fs::write(staging.dir.join(&file), role).unwrap();
            disks.push(StoredDisk {
                role: role.into(),
                file,
                virtual_size: 1 << 20,
                file_bytes: (what == What::Snapshot).then_some(role.len() as u64),
                ..StoredDisk::default()
            });
        }
        let base = base_of(&plan, None).unwrap();
        match what {
            What::Layer => LayerFile {
                name: name.into(),
                instance: "i".into(),
                state: LayerState::Ready,
                origin: LayerOrigin::new_layer(),
                base,
                disks,
                ..LayerFile::default()
            }
            .write(&staging.dir),
            What::Snapshot => SnapshotFile {
                name: name.into(),
                instance: "i".into(),
                tag: "t".into(),
                base,
                disks,
                compat: Compat::of(&plan, &facts(&plan).unwrap(), None, Some("JP24")).unwrap(),
                ..SnapshotFile::default()
            }
            .write(&staging.dir),
        }
        .unwrap();
        staging.publish(name).unwrap()
    }

    /// The record of a running session of `i`, this process as its supervisor.
    fn live_session(c: &Checkout, change: impl FnOnce(&mut Record)) -> Record {
        let r = session::reserve(&c.repo, "i", Duration::from_secs(60)).unwrap();
        session::update(&r.paths, |r| {
            r.state = SessionState::Running;
            r.supervisor = process::identify(std::process::id() as i32);
            change(r);
        })
        .unwrap()
    }

    fn on_layer(name: &str, dir: &Path) -> Option<Disks> {
        Some(Disks {
            mode: DiskMode::Layer,
            layer: Some(name.into()),
            directory: Some(dir.to_path_buf()),
            ..Disks::default()
        })
    }

    fn codes(report: &Value) -> Vec<&str> {
        let problems = report["problems"].as_array().unwrap();
        problems.iter().map(|p| p["code"].as_str().unwrap()).collect()
    }

    /// Another test's child holds this process's descriptors from fork to
    /// exec, so a lock just dropped can stay held for that long.
    fn soon(mut done: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while !done() {
            if Instant::now() > until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[test]
    fn names_are_checked_before_they_are_paths() {
        let c = Checkout::new();
        for ok in ["a", "0", "booted-2.x_y", &"n".repeat(64)] {
            check_name(What::Layer, ok).unwrap();
        }
        for bad in [
            "",
            ".",
            "..",
            ".new-x",
            "-r",
            "a/b",
            "../x",
            "a b",
            "a\0",
            "é",
            &"n".repeat(65),
        ] {
            assert_eq!(
                check_name(What::Snapshot, bad).unwrap_err().code,
                "invalid_name",
                "{bad:?}"
            );
            assert_eq!(
                entry_dir(&c.repo, What::Layer, "i", bad).unwrap_err().code,
                "invalid_name"
            );
            assert_eq!(remove(&c.repo, What::Layer, "i", bad).unwrap_err().code, "invalid_name");
        }
        assert!(entry_dir(&c.repo, What::Layer, "../i", "a").is_err());
        assert_eq!(
            entry_dir(&c.repo, What::Snapshot, "i", "a").unwrap(),
            c.root.join("build/snapshots/i/a")
        );
    }

    #[test]
    fn publishing_and_name_collisions() {
        let c = Checkout::new();
        let staging = Staging::new(&c.repo, What::Layer, "i").unwrap();
        let partial = staging.dir.clone();
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(&partial), 0o700);
        assert_eq!(mode(&partial.join(".lock")), 0o600);
        assert_eq!(mode(&root(&c.repo, What::Layer)), 0o700);
        // Unseen until it is published, and locked from before that on.
        assert!(dependents(&c.repo, "i", None).unwrap().is_empty());
        assert_eq!(lock_dir(&partial, false).unwrap_err().code, "directory_busy");
        let (dir, lock) = staging.publish("a").unwrap();
        assert!(dir.ends_with("build/layers/i/a") && !partial.exists());
        assert!(lock.is_current(&dir));
        assert_eq!(
            lock_entry(&c.repo, What::Layer, "i", "a", false).unwrap_err().code,
            "layer_busy"
        );

        // A taken name: refused, nothing left, and the first one untouched.
        fs::write(dir.join("mine"), b"1").unwrap();
        let second = Staging::new(&c.repo, What::Layer, "i").unwrap();
        let partial = second.dir.clone();
        let e = second.publish("a").unwrap_err();
        assert_eq!((e.code.as_str(), e.status), ("layer_exists", Status::Conflict));
        assert!(!partial.exists() && dir.join("mine").exists());
        // An empty directory of the name counts too; rename alone would
        // replace it.
        fs::create_dir(dir.with_file_name("empty")).unwrap();
        let third = Staging::new(&c.repo, What::Layer, "i").unwrap();
        assert_eq!(third.publish("empty").unwrap_err().code, "layer_exists");
        // The same name is free among snapshots.
        let s = Staging::new(&c.repo, What::Snapshot, "i").unwrap();
        s.publish("a").unwrap();
        let s = Staging::new(&c.repo, What::Snapshot, "i").unwrap();
        assert_eq!(s.publish("a").unwrap_err().code, "snapshot_exists");
    }

    #[test]
    fn removal_waits_for_nobody() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Layer, "a");
        let id = live_session(&c, |r| r.disks = on_layer("a", &dir)).id;
        let e = remove(&c.repo, What::Layer, "i", "a").unwrap_err();
        assert_eq!((e.code.as_str(), e.status), ("layer_busy", Status::Conflict));
        assert_eq!(e.details.unwrap()["sessions"], json!([id]));
        drop(lock);
        // Shared, as a restore holds its snapshot.
        let shared = lock_entry(&c.repo, What::Layer, "i", "a", false).unwrap();
        assert!(lock_entry(&c.repo, What::Layer, "i", "a", false).is_ok());
        assert_eq!(remove(&c.repo, What::Layer, "i", "a").unwrap_err().code, "layer_busy");
        assert!(dir.join("layer.json").exists());
        drop(shared);

        let v = remove(&c.repo, What::Layer, "i", "a").unwrap();
        assert_eq!((v["instance"].as_str(), v["name"].as_str()), (Some("i"), Some("a")));
        assert!(v["freed_bytes"].as_u64().unwrap() > 0);
        let parent = c.root.join("build/layers/i");
        assert_eq!(subdirs(&parent), Vec::<String>::new());
        let e = remove(&c.repo, What::Layer, "i", "a").unwrap_err();
        assert_eq!((e.code.as_str(), e.status), ("layer_not_found", Status::InvalidRequest));
        // Looking for one of an instance that never had any makes nothing.
        assert_eq!(
            remove(&c.repo, What::Snapshot, "j", "a").unwrap_err().code,
            "snapshot_not_found"
        );
        assert!(!c.root.join("build/snapshots").exists());
    }

    /// A probe, or a child between fork and exec, is not a user.
    #[test]
    fn an_exclusive_acquire_outlasts_a_glance() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Snapshot, "a");
        drop(lock);
        let glance = lock_dir(&dir, false).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(80));
                drop(glance);
            });
            lock_entry(&c.repo, What::Snapshot, "i", "a", true).unwrap();
        });
    }

    #[test]
    fn removal_with_the_instance_gone_and_the_metadata_unreadable() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Snapshot, "a");
        drop(lock);
        fs::write(dir.join("snapshot.json"), b"{").unwrap();
        // A directory put back from a backup that left dot files out.
        fs::remove_file(dir.join(".lock")).unwrap();
        fs::remove_dir_all(c.repo.instances_dir().join("i")).unwrap();
        remove(&c.repo, What::Snapshot, "i", "a").unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn the_holder_removes_and_a_stale_lock_does_not() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Layer, "a");
        remove_locked(&c.repo, What::Layer, "i", "a", lock).unwrap();
        assert!(!dir.exists());

        let (dir, lock) = publish(&c, What::Layer, "b");
        fs::rename(&dir, dir.with_file_name("aside")).unwrap();
        publish(&c, What::Layer, "b");
        assert!(!lock.is_current(&dir));
        let e = remove_locked(&c.repo, What::Layer, "i", "b", lock).unwrap_err();
        assert_eq!(e.code, "layer_not_found");
        assert!(dir.exists());
    }

    /// As start hands a layer to the supervisor and QEMU.
    #[test]
    fn a_lock_lives_as_long_as_its_descriptor() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Layer, "a");
        // SAFETY: fcntl on descriptors this test owns.
        let flags = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags(lock.fd()) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        let fd = lock.into_raw_fd();
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        // SAFETY: fd came out of into_raw_fd.
        let lock = unsafe { EntryLock::adopt(fd, true, &dir) }.unwrap();
        assert_eq!(flags(fd) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        drop(lock);
        assert!(held(&dir));
        assert!(lock_dir(&dir, true).is_err());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(soon(|| !held(&dir)));

        // Adopted in its own mode a shared lock stays shared, and a descriptor
        // of something else is no lock.
        let shared = lock_dir(&dir, false).unwrap().into_raw_fd();
        // SAFETY: as above.
        let _shared = unsafe { EntryLock::adopt(shared, false, &dir) }.unwrap();
        lock_dir(&dir, false).unwrap();
        let other = File::open(dir.join("layer.json")).unwrap().into_raw_fd();
        // SAFETY: as above.
        let e = unsafe { EntryLock::adopt(other, true, &dir) }.unwrap_err();
        assert_eq!(e.code, "lock_not_held");
    }

    #[test]
    fn a_link_is_not_a_lock() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Layer, "a");
        drop(lock);
        let target = c.root.join("target");
        fs::remove_file(dir.join(".lock")).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(".lock")).unwrap();
        assert_eq!(lock_dir(&dir, true).unwrap_err().code, "io_error");
        assert!(!target.exists());
    }

    #[test]
    fn a_sessions_disks_are_locked_before_they_have_their_name() {
        let c = Checkout::new();
        let dir = c.root.join("disks");
        let lock = make_locked_dir(&dir).unwrap();
        assert!(lock.is_current(&dir) && held(&dir));
        fs::write(dir.join("rootfs.qcow2"), b"x").unwrap();
        assert!(make_locked_dir(&dir).is_err());
        assert_eq!(partials(&c.root), Vec::<PathBuf>::new());
        delete_locked(&dir, lock).unwrap();
        assert!(!dir.exists());
        assert_eq!(lock_dir(&dir, true).unwrap_err().code, "directory_not_found");
    }

    #[test]
    fn sweeping_takes_the_abandoned_and_nothing_else() {
        let c = Checkout::new();
        assert!(sweep_partials(&c.repo).is_empty());
        let live = Staging::new(&c.repo, What::Snapshot, "i").unwrap();
        fs::write(live.dir.join("rootfs.qcow2"), b"half").unwrap();
        let (kept, _lock) = publish(&c, What::Layer, "a");
        let layers = kept.parent().unwrap();
        // Killed between mkdir and the lock, with the lock but no longer
        // holding it, and halfway through a removal.
        for name in [".new-nolock", ".new-dead", ".gone-dead"] {
            fs::create_dir(layers.join(name)).unwrap();
            fs::write(layers.join(name).join("rootfs.qcow2"), b"half").unwrap();
        }
        for name in [".new-dead", ".gone-dead"] {
            fs::write(layers.join(name).join(".lock"), b"").unwrap();
        }
        let removed = sweep_partials(&c.repo);
        assert_eq!(removed.len(), 3, "{removed:?}");
        assert!(live.dir.join("rootfs.qcow2").exists() && kept.join("layer.json").exists());
        assert_eq!(subdirs(layers), ["a"]);
        assert!(sweep_partials(&c.repo).is_empty());

        // The live one, once its maker dies without dropping it.
        let mut live = live;
        drop(live.lock.take());
        assert!(soon(|| sweep_partials(&c.repo) == [live.dir.clone()]));
        assert!(!live.dir.exists());
    }

    /// Sweeps racing makers: with mkdir, the lock file and its flock not all
    /// under the parent lock, a sweep finds an entry without a lock, or with
    /// one not taken yet, and deletes it under its maker.
    #[test]
    fn a_sweep_never_takes_an_entry_being_made() {
        let c = Checkout::new();
        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while !over.load(Ordering::Relaxed) {
                        sweep_partials(&c.repo);
                    }
                });
            }
            let makers: Vec<_> = (0..4)
                .map(|t| {
                    let c = &c;
                    s.spawn(move || {
                        for n in 0..60 {
                            let staging = Staging::new(&c.repo, What::Layer, "i").unwrap();
                            assert!(staging.lock().is_current(&staging.dir), "swept at once");
                            fs::write(staging.dir.join("x"), b"x").unwrap();
                            std::thread::yield_now();
                            assert!(staging.dir.join("x").exists(), "swept while being made");
                            if n % 2 == 0 {
                                let name = format!("t{t}-{n}");
                                let (dir, lock) = staging.publish(&name).unwrap();
                                assert!(lock.is_current(&dir) && dir.join("x").exists());
                                drop(lock);
                                remove(&c.repo, What::Layer, "i", &name).unwrap();
                            }
                        }
                    })
                })
                .collect();
            let results: Vec<_> = makers.into_iter().map(|m| m.join()).collect();
            over.store(true, Ordering::Relaxed);
            for r in results {
                r.unwrap();
            }
        });
        let parent = c.root.join("build/layers/i");
        assert!(soon(|| {
            sweep_partials(&c.repo);
            subdirs(&parent).is_empty()
        }));
    }

    /// Two makers of one name: one gets it.
    #[test]
    fn one_name_is_published_once() {
        let c = Checkout::new();
        let won: usize = std::thread::scope(|s| {
            let all: Vec<_> = (0..6)
                .map(|_| {
                    s.spawn(|| {
                        let staging = Staging::new(&c.repo, What::Snapshot, "i").unwrap();
                        match staging.publish("same") {
                            Ok(_) => 1,
                            Err(e) => {
                                assert_eq!(e.code, "snapshot_exists");
                                0
                            }
                        }
                    })
                })
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(won, 1);
        assert_eq!(subdirs(&c.root.join("build/snapshots/i")), ["same"]);
    }

    #[test]
    fn what_may_no_longer_be_is_not_published() {
        let c = Checkout::new();
        let staging = Staging::new(&c.repo, What::Snapshot, "i").unwrap();
        let late = Error::timeout("snapshot_timeout", "late");
        let e = staging.publish_if("s", || Err(late)).unwrap_err();
        assert_eq!(e.code, "snapshot_timeout");
        assert!(subdirs(&c.root.join("build/snapshots/i")).is_empty());
    }

    #[test]
    fn dependents_with_and_without_a_base() {
        let c = Checkout::new();
        publish(&c, What::Layer, "old");
        let data = File::options().write(true).open(c.image("data.img")).unwrap();
        data.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        publish(&c, What::Layer, "work");
        publish(&c, What::Snapshot, "booted");
        let (broken, _lock) = publish(&c, What::Snapshot, "broken");
        fs::write(broken.join("snapshot.json"), b"{}").unwrap();
        let _partial = Staging::new(&c.repo, What::Layer, "i").unwrap();

        let all = dependents(&c.repo, "i", None).unwrap();
        assert_eq!(all.layers, ["old", "work"]);
        assert_eq!(all.snapshots, ["booted", "broken"]);
        let base = base_of(&c.plan(&[]), None).unwrap();
        let mine = dependents(&c.repo, "i", Some(&base)).unwrap();
        assert_eq!(mine.layers, ["work"]);
        // Unreadable counts: nothing shows that it is lost already.
        assert_eq!(mine.snapshots, ["booted", "broken"]);
        assert!(dependents(&c.repo, "j", None).unwrap().is_empty());
        assert!(dependents(&c.repo, "../i", None).is_err());

        // The same images under another path, through a linked directory.
        std::os::unix::fs::symlink(&c.root, c.root.join("again")).unwrap();
        let mut other = base.clone();
        for d in &mut other.disks {
            d.path = c.root.join("again").join(d.path.strip_prefix(&c.root).unwrap());
            assert!(d.path.is_file(), "{}", d.path.display());
        }
        assert_eq!(dependents(&c.repo, "i", Some(&other)).unwrap(), mine);
        // Or moved, with the settings following them. The older layer may lie
        // on something that comes back, for all anyone can tell now.
        let mut moved = base.clone();
        for d in &mut moved.disks {
            let to = d.path.with_extension("moved");
            fs::rename(&d.path, &to).unwrap();
            d.path = to;
        }
        assert_eq!(dependents(&c.repo, "i", Some(&moved)).unwrap(), all);

        // Nothing says what is in a directory that cannot be listed. Root can.
        let dir = c.root.join("build/layers/i");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::read_dir(&dir).is_err() {
            assert_eq!(dependents(&c.repo, "i", None).unwrap_err().code, "io_error");
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        // Nor of one behind a link to a disk that is not mounted now.
        for kept in ["build/layers/i", "build/layers"] {
            let (dir, away) = (c.root.join(kept), c.root.join("away"));
            fs::rename(&dir, &away).unwrap();
            std::os::unix::fs::symlink(c.root.join("unmounted"), &dir).unwrap();
            assert_eq!(dependents(&c.repo, "i", None).unwrap_err().code, "io_error", "{kept}");
            fs::remove_file(&dir).unwrap();
            fs::rename(&away, &dir).unwrap();
        }
        assert_eq!(dependents(&c.repo, "i", None).unwrap(), all);
    }

    #[test]
    fn unknown_fields_survive_a_rewrite() {
        let c = Checkout::new();
        let (dir, _lock) = publish(&c, What::Layer, "a");
        let path = dir.join("layer.json");
        let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v["later"] = json!({ "a": [1] });
        v["origin"]["later"] = json!(1);
        v["base"]["later"] = json!("x");
        v["base"]["disks"][0]["later"] = json!(true);
        v["disks"][1]["later"] = json!(null);
        fs::write(&path, v.to_string()).unwrap();
        let mut f = LayerFile::read(&dir).unwrap();
        f.last_session = Some("abcdefghij".into());
        f.write(&dir).unwrap();
        v["last_session"] = json!("abcdefghij");
        let now: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(now, v);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn metadata_that_is_not_understood_is_refused() {
        let c = Checkout::new();
        let (dir, _lock) = publish(&c, What::Snapshot, "a");
        let path = dir.join("snapshot.json");
        let good: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for (key, value) in [
            ("schema", json!("qengine.layer")),
            ("schema_version", json!(3)),
            // 2 is read, but says that the network matters, and this names none.
            ("schema_version", json!(2)),
            ("tag", json!(7)),
            (
                "disks",
                json!([{ "role": "rootfs", "file": "../../../instances/i/rootfs.img" }]),
            ),
        ] {
            let mut v = good.clone();
            v[key] = value;
            fs::write(&path, v.to_string()).unwrap();
            let e = SnapshotFile::read(&dir).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.status),
                ("snapshot_unreadable", Status::Conflict),
                "{key}"
            );
        }
        // One with nothing but what it is reads, and matches no launch.
        fs::write(&path, r#"{"schema":"qengine.snapshot","schema_version":1}"#).unwrap();
        assert!(!SnapshotFile::read(&dir).unwrap().console.prompt_seen);
        fs::write(&path, r#"{"schema":"qengine.layer","schema_version":1}"#).unwrap();
        fs::rename(&path, dir.join("layer.json")).unwrap();
        assert_eq!(LayerFile::read(&dir).unwrap().state, LayerState::Restoring);
    }

    #[test]
    fn layer_reports_and_who_uses_them() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Layer, "a");
        let report = || layer_report(&c.repo, "i", "a").unwrap();
        // Held, and no record says by whom: the lock is what tells.
        let v = report();
        assert_eq!((&v["locked"], &v["in_use_by"]), (&json!(true), &Value::Null));
        assert_eq!((&v["usable"], &v["state"]), (&json!(true), &json!("ready")));
        assert_eq!(v["directory"], json!(dir));
        assert!(v["size_bytes"].as_u64().unwrap() > 0 && v["apparent_bytes"].as_u64().unwrap() > 0);
        assert_eq!(v["origin"]["kind"], "new");
        drop(lock);
        assert!(soon(|| report()["locked"] == false));

        // A live record is believed without asking the lock; an ended one is
        // not a user.
        let r = live_session(&c, |r| r.disks = on_layer("a", &dir));
        let v = report();
        assert_eq!((&v["locked"], &v["in_use_by"]), (&json!(true), &json!(r.id)));
        session::update(&r.paths, |r| r.state = SessionState::Exited).unwrap();
        assert_eq!(report()["in_use_by"], Value::Null);

        // Being restored into, and left like that.
        let mut f = LayerFile::read(&dir).unwrap();
        f.state = LayerState::Restoring;
        f.write(&dir).unwrap();
        let lock = lock_dir(&dir, true).unwrap();
        let v = report();
        assert_eq!((&v["state"], codes(&v)), (&json!("restoring"), vec!["layer_restoring"]));
        drop(lock);
        assert!(soon(|| report()["state"] == "incomplete"));
        let v = report();
        assert_eq!((&v["usable"], codes(&v)), (&json!(false), vec!["layer_incomplete"]));
        f.state = LayerState::Ready;
        f.write(&dir).unwrap();

        fs::remove_file(dir.join("data.qcow2")).unwrap();
        assert_eq!(codes(&report()), ["overlay_missing"]);
        fs::write(c.image("rootfs.img"), fs::read(c.image("data.img")).unwrap()).unwrap();
        assert_eq!(codes(&report()), ["overlay_missing", "base_changed"]);
        fs::remove_dir_all(c.repo.instances_dir().join("i")).unwrap();
        assert_eq!(codes(&report()), ["overlay_missing", "instance_not_found"]);
        assert_eq!(layer_report(&c.repo, "i", "b").unwrap_err().code, "layer_not_found");
    }

    #[test]
    fn an_unreadable_entry_is_listed() {
        let c = Checkout::new();
        let (_, _a) = publish(&c, What::Layer, "a");
        let (broken, _b) = publish(&c, What::Layer, "broken");
        fs::write(broken.join("layer.json"), b"not json").unwrap();
        let (copied, _c) = publish(&c, What::Layer, "copied");
        fs::copy(c.root.join("build/layers/i/a/layer.json"), copied.join("layer.json")).unwrap();
        fs::create_dir(broken.with_file_name("not a name")).unwrap();
        let _partial = Staging::new(&c.repo, What::Layer, "i").unwrap();
        let all = layer_reports(&c.repo, None).unwrap();
        let names: Vec<&str> = all.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["a", "broken", "copied", "not a name"]);
        assert_eq!(all[0]["usable"], true);
        for v in &all[1..] {
            assert_eq!(v["usable"], false);
            assert_eq!(codes(v), ["layer_unreadable"], "{v}");
            assert!(v["directory"].is_string());
        }
        assert_eq!(layer_reports(&c.repo, Some("i")).unwrap().len(), 4);
        assert!(layer_reports(&c.repo, Some("j")).unwrap().is_empty());
        assert!(layer_reports(&c.repo, Some("a/b")).is_err());

        let (broken, _s) = publish(&c, What::Snapshot, "s");
        fs::remove_file(broken.join("snapshot.json")).unwrap();
        let all = snapshot_reports(&c.repo, None).unwrap();
        assert_eq!(
            (codes(&all[0]), &all[0]["usable"]),
            (vec!["snapshot_unreadable"], &json!(false))
        );
    }

    #[test]
    fn snapshot_reports_cheap_and_full() {
        let c = Checkout::new();
        let (dir, _lock) = publish(&c, What::Snapshot, "s");
        let v = &snapshot_reports(&c.repo, Some("i")).unwrap()[0];
        assert_eq!((&v["usable"], &v["checked"]), (&json!(true), &json!("cheap")));
        assert!(v.get("mismatches").is_none());

        let plan = c.plan(&[("MEM", "2048")]);
        let base = base_of(&plan, Some("b2")).unwrap();
        let compat = Compat::of(&plan, &facts(&plan).unwrap(), None, Some("JP24")).unwrap();
        let against = Against {
            base: &base,
            compat: &compat,
            compared_with: json!({ "display": "vnc" }),
        };
        let v = snapshot_report(&c.repo, "i", "s", Some(&against)).unwrap();
        assert_eq!((&v["usable"], &v["checked"]), (&json!(false), &json!("full")));
        assert_eq!(v["compared_with"]["display"], "vnc");
        assert_eq!(codes(&v), ["base_changed", "snapshot_incompatible"]);
        assert_eq!(v["mismatches"][0]["field"], "memory_mib");
        assert_eq!(v["mismatches"][1]["field"], "base.build_id");
        assert_eq!(v["copy"]["fits"], true);
        assert!(v["copy"]["needed_bytes"].as_u64().unwrap() >= MARGIN);

        // Cut short, as a copy of build/ onto a full disk leaves it.
        fs::write(dir.join("rootfs.qcow2"), b"ro").unwrap();
        let v = snapshot_report(&c.repo, "i", "s", None).unwrap();
        assert_eq!(codes(&v), ["overlay_changed"]);
    }

    #[test]
    fn a_snapshot_is_in_use_while_it_is_copied() {
        let c = Checkout::new();
        let (dir, lock) = publish(&c, What::Snapshot, "s");
        drop(lock);
        let _shared = lock_dir(&dir, false).unwrap();
        let r = live_session(&c, |r| {
            r.restore = Some(Restore {
                snapshot: "s".into(),
                phase: "copying".into(),
                ..Restore::default()
            });
        });
        let e = remove(&c.repo, What::Snapshot, "i", "s").unwrap_err();
        assert_eq!(e.code, "snapshot_busy");
        assert_eq!(e.details.unwrap()["sessions"], json!([r.id]));
        // Past the copy it is not that session that holds it.
        session::update(&r.paths, |r| r.restore.as_mut().unwrap().phase = "loading".into()).unwrap();
        let e = remove(&c.repo, What::Snapshot, "i", "s").unwrap_err();
        assert_eq!(e.details.unwrap()["sessions"], json!([]));
    }

    #[test]
    fn the_space_check_at_its_edges() {
        let gib = 1 << 30;
        let need = gib + 5 + MARGIN;
        let p = judge(false, gib, 5, need, 0);
        assert_eq!((p.method, p.needed_bytes, p.fits), (FULL, need, true));
        assert!(!judge(false, gib, 5, need - 1, 0).fits);
        // What another restore is still writing is not free.
        assert!(judge(false, gib, 5, need + 100, 100).fits);
        let p = judge(false, gib, 5, need + 100, 101);
        assert_eq!((p.available_bytes, p.fits), (need - 1, false));
        // More reserved than there is, which a nearly done copy can look like.
        assert_eq!(judge(false, 0, 0, 10, 11).available_bytes, 0);
        // Shared data takes nothing.
        let p = judge(true, gib, 5, MARGIN + 5, 0);
        assert_eq!((p.method, p.needed_bytes, p.fits), (REFLINK, MARGIN + 5, true));
        assert!(!judge(false, u64::MAX, 5, u64::MAX - 1, 0).fits);

        let to = Path::new("/x");
        let e = judge(false, gib, 5, need - 1, 0).require(to).unwrap_err();
        assert_eq!((e.code.as_str(), e.status), ("insufficient_space", Status::Conflict));
        assert_eq!(
            e.details.unwrap(),
            json!({ "needed_bytes": need, "available_bytes": need - 1, "path": "/x" })
        );
    }

    #[test]
    fn live_copies_reserve_their_space() {
        let c = Checkout::new();
        let state = session::state_root(&c.repo);
        let to = state.join("next/disks");
        assert_eq!(reserved_bytes(&state, &to), 0);
        let restoring = |phase: &str, needed_bytes: u64| {
            let restore = Restore {
                phase: phase.into(),
                space: Space {
                    needed_bytes,
                    ..Space::default()
                },
                ..Restore::default()
            };
            live_session(&c, |r| r.restore = Some(restore))
        };
        let first = restoring("copying", 1000);
        restoring("copying", 200);
        restoring("observing", 50);
        assert_eq!(reserved_bytes(&state, &to), 1200);
        session::update(&first.paths, |r| r.state = SessionState::Failed).unwrap();
        assert_eq!(reserved_bytes(&state, &to), 200);
        // A snapshot being made takes its state beside the disks and its copy
        // where it goes, here the same filesystem.
        let maker = live_session(&c, |r| {
            r.disks = Some(crate::restore::Disks {
                directory: Some(state.join("maker/disks")),
                ..Default::default()
            });
            r.operation = Some(crate::restore::Operation {
                partial: Some(state.join(".new-1")),
                state_bytes: 30,
                copy_bytes: 4,
                ..Default::default()
            });
        });
        assert_eq!(reserved_bytes(&state, &to), 234);
        session::update(&maker.paths, |r| r.operation = None).unwrap();
        assert_eq!(reserved_bytes(&state, &to), 200);

        // Into a directory that is not there yet, with the reservation off.
        let files = [c.image("data.img")];
        let all = plan_copy(&files, &to, 7, 0).unwrap();
        let less = plan_copy(&files, &to, 7, 1 << 40).unwrap();
        assert!(all.fits && less.available_bytes < all.available_bytes);
        assert_eq!(all.needed_bytes >= MARGIN + 100_007, all.method == FULL);
    }

    /// 64 MiB with data at the start, in the middle and none at the end.
    fn sparse(path: &Path) {
        let f = File::create(path).unwrap();
        f.set_len(64 << 20).unwrap();
        f.write_all_at(&[7u8; 5000], 0).unwrap();
        f.write_all_at(&vec![9u8; 3 << 20], (20 << 20) + 123).unwrap();
        f.sync_all().unwrap();
    }

    #[test]
    fn a_copy_is_equal_private_and_sparse() {
        let c = Checkout::new();
        let (a, b, to) = (c.root.join("a"), c.root.join("b"), c.root.join("to"));
        sparse(&a);
        fs::write(&b, b"small").unwrap();
        make_private(&to).unwrap();
        // A second attempt finds the first one's copy there.
        fs::write(to.join("a"), vec![3u8; 100]).unwrap();
        fs::set_permissions(&b, fs::Permissions::from_mode(0o644)).unwrap();
        let shared = has_reflink(&c.root, &to);
        let done = copy_files(&[a.clone(), b.clone()], &to, &|| false).unwrap();
        assert_eq!(done.method, if shared { REFLINK } else { FULL });
        assert!(done.bytes >= (3 << 20) && done.bytes < 16 << 20, "{}", done.bytes);
        for f in [&a, &b] {
            let copy = to.join(f.file_name().unwrap());
            assert!(fs::read(f).unwrap() == fs::read(&copy).unwrap());
            let m = fs::metadata(&copy).unwrap();
            assert_eq!(m.mode() & 0o777, 0o600);
            assert!(m.blocks() * 512 < 16 << 20, "{} blocks", m.blocks());
        }
        assert_eq!(subdirs(&to), Vec::<String>::new());

        // Never onto itself, which would delete the only copy first.
        assert_eq!(
            copy_files(std::slice::from_ref(&a), &c.root, &|| false)
                .unwrap_err()
                .code,
            "copy_failed"
        );
        assert!(a.exists());
        // A failure takes back what was copied before it.
        let missing = c.root.join("missing");
        let e = copy_files(&[b.clone(), missing], &to, &|| false).unwrap_err();
        assert_eq!((e.code.as_str(), to.join("b").exists()), ("copy_failed", false));
    }

    /// The plain copy by itself, on a filesystem that would share the data too.
    #[test]
    fn a_plain_copy_keeps_the_holes() {
        let c = Checkout::new();
        let (a, b) = (c.root.join("a"), c.root.join("b"));
        sparse(&a);
        let (src, dst) = (File::open(&a).unwrap(), create(&b).unwrap());
        let failed = |e: io::Error| Stopped::Failed(a.clone(), e);
        assert!(copy_data(&src, &dst, 64 << 20, &|| false, &failed).is_ok());
        dst.sync_all().unwrap();
        assert!(fs::read(&a).unwrap() == fs::read(&b).unwrap());
        assert!(fs::metadata(&b).unwrap().blocks() * 512 < 16 << 20);
        assert_eq!(data_bytes(&a).unwrap(), data_bytes(&b).unwrap());
    }

    #[test]
    fn a_stopped_copy_leaves_nothing() {
        let c = Checkout::new();
        let (a, b, to) = (c.root.join("a"), c.root.join("b"), c.root.join("to"));
        fs::write(&a, b"small").unwrap();
        fs::write(&b, vec![5u8; 8 << 20]).unwrap();
        make_private(&to).unwrap();
        for after in [0, 1, 2, 5] {
            let asked = Cell::new(0);
            let stop = || {
                asked.set(asked.get() + 1);
                asked.get() > after
            };
            let e = copy_files(&[a.clone(), b.clone()], &to, &stop).unwrap_err();
            assert_eq!((e.code.as_str(), e.status), ("cancelled", Status::Cancelled));
            assert_eq!(fs::read_dir(&to).unwrap().count(), 0, "after {after}");
            if has_reflink(&c.root, &to) {
                return;
            }
        }
    }

    /// In a user namespace, where a small tmpfs can be mounted without root.
    /// RLIMIT_FSIZE would be simpler and gives EFBIG, not ENOSPC.
    #[test]
    fn a_full_disk_is_insufficient_space() {
        const NAME: &str = "store::tests::a_full_disk_is_insufficient_space";
        if let Some(root) = std::env::var_os("QENGINE_TEST_FULL_DISK") {
            let to = PathBuf::from(&root).join("small");
            let files = [PathBuf::from(&root).join("a"), PathBuf::from(&root).join("b")];
            let e = copy_files(&files, &to, &|| false).unwrap_err();
            assert_eq!((e.code.as_str(), e.status), ("insufficient_space", Status::Conflict));
            let d = e.details.unwrap();
            assert_eq!(d["needed_bytes"], (8 << 20) + 4096);
            assert!(d["available_bytes"].as_u64().unwrap() <= 4 << 20);
            assert_eq!(fs::read_dir(&to).unwrap().count(), 0);
            assert!(!plan_copy(&files, &to, 0, 0).unwrap().fits);
            return;
        }
        let c = Checkout::new();
        fs::write(c.root.join("a"), vec![1u8; 4096]).unwrap();
        fs::write(c.root.join("b"), vec![1u8; 8 << 20]).unwrap();
        fs::create_dir(c.root.join("small")).unwrap();
        let out = Command::new("unshare")
            .args(["-Urm", "sh", "-c"])
            .arg("mount -t tmpfs -o size=4m tmpfs \"$1/small\" || exit 99; exec \"$2\" --exact \"$3\" --nocapture")
            .arg("sh")
            .arg(&c.root)
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env("QENGINE_TEST_FULL_DISK", &c.root)
            .output();
        let text = |o: &Output| {
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )
        };
        match out {
            Ok(o) if o.status.success() => assert!(text(&o).contains("1 passed"), "{}", text(&o)),
            Ok(o) if text(&o).contains("panicked") => panic!("{}", text(&o)),
            Ok(o) => eprintln!("skipped, no user namespace with a tmpfs here: {}", text(&o).trim()),
            Err(e) => eprintln!("skipped, no unshare here: {e}"),
        }
    }

    #[test]
    fn qemu_img_is_the_one_beside_qemu() {
        let c = Checkout::new();
        let beside = c.root.join("qemu-img");
        script(&beside, "exit 0");
        assert_eq!(qemu_img(&c.plan(&[])).unwrap(), beside);
        // Behind a link to QEMU alone.
        let real = c.root.join("cellar");
        fs::create_dir(&real).unwrap();
        for name in ["qemu-img", "qemu-system-aarch64"] {
            fs::rename(c.root.join(name), real.join(name)).unwrap();
        }
        let qemu = c.root.join("qemu-system-aarch64");
        std::os::unix::fs::symlink(real.join("qemu-system-aarch64"), &qemu).unwrap();
        assert_eq!(qemu_img(&c.plan(&[])).unwrap(), real.join("qemu-img"));
        // Neither: PATH's, or a refusal that names what is missing.
        fs::remove_file(real.join("qemu-img")).unwrap();
        match qemu_img(&c.plan(&[])) {
            Ok(p) => assert!(p.ends_with("qemu-img") && !p.starts_with(&c.root)),
            Err(e) => assert_eq!((e.code.as_str(), e.status), ("qemu_img_missing", Status::Unsupported)),
        }
    }

    fn real_qemu_img() -> Option<PathBuf> {
        let found = host::which("qemu-img", std::env::var_os("PATH").as_ref());
        if found.is_none() {
            eprintln!("skipped, qemu-img is not installed");
        }
        found
    }

    #[test]
    fn overlays_and_leftover_snapshots_with_a_real_qemu_img() {
        let Some(img) = real_qemu_img() else { return };
        let c = Checkout::new();
        let plan = c.plan(&[]);
        let staging = Staging::new(&c.repo, What::Layer, "i").unwrap();
        let disks = create_overlays(&img, &plan, &staging.dir).unwrap();
        let named: Vec<(&str, &str, u64)> = disks
            .iter()
            .map(|d| (d.role.as_str(), d.file.as_str(), d.virtual_size))
            .collect();
        assert_eq!(
            named,
            [("rootfs", "rootfs.qcow2", 256 << 10), ("data", "data.qcow2", 100_352)]
        );
        // The size a snapshot records for it is the overlay's own.
        let compat = Compat::of(&plan, &facts(&plan).unwrap(), None, None).unwrap();
        assert_eq!(compat.disks[1].virtual_size, disks[1].virtual_size);
        let file = staging.dir.join("rootfs.qcow2");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        let info = run_img(
            &img,
            &["info", "--output=json"]
                .map(OsStr::new)
                .iter()
                .copied()
                .chain([file.as_os_str()])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let info: Value = serde_json::from_slice(&info.stdout).unwrap();
        assert_eq!(info["backing-filename"], json!(c.image("rootfs.img")));
        assert_eq!(info["backing-filename-format"], "raw");
        check_copy(&img, &file, None).unwrap();

        // Nothing left behind: no qemu-img is run, as this one would show.
        assert_eq!(
            drop_snapshots(Path::new("/nonexistent"), &staging.dir, &disks, false).unwrap(),
            0
        );
        assert_eq!(drop_snapshots(&img, &staging.dir, &disks, true).unwrap(), 0);
        let tag = |name: &str| {
            let args = ["snapshot", "-c", name].map(OsStr::new);
            let out = run_img(&img, &[&args[..], &[file.as_os_str()]].concat()).unwrap();
            assert!(out.status.success());
        };
        tag("t1");
        check_copy(&img, &file, Some("t1")).unwrap();
        assert_eq!(vm_state_bytes(&img, &file, "t1").unwrap(), 0);
        assert_eq!(check_copy(&img, &file, Some("t2")).unwrap_err().code, "overlay_corrupt");
        tag("t2");
        // One more than the one it is for.
        assert_eq!(check_copy(&img, &file, Some("t1")).unwrap_err().code, "overlay_corrupt");
        assert_eq!(drop_snapshots(&img, &staging.dir, &disks, false).unwrap(), 2);
        assert_eq!(header(&file).unwrap().snapshots, 0);
        assert!(vm_state_bytes(&img, &file, "t1").is_err());

        // Clusters nothing refers to, as a QEMU killed inside savevm leaves:
        // a second reference in the refcount block at the third cluster.
        let f = File::options().read(true).write(true).open(&file).unwrap();
        let mut table = [0u8; 8];
        f.read_exact_at(&mut table, 48).unwrap();
        let mut block = [0u8; 8];
        f.read_exact_at(&mut block, u64::from_be_bytes(table)).unwrap();
        f.write_all_at(&[0, 1], u64::from_be_bytes(block) + 2 * 40).unwrap();
        f.set_len(41 * 65536).unwrap();
        let leaks = || {
            let args = ["check", "-f", "qcow2"].map(OsStr::new);
            run_img(&img, &[&args[..], &[file.as_os_str()]].concat())
                .unwrap()
                .status
                .code()
        };
        assert_eq!(leaks(), Some(3));
        // Only space, so a copy with some still passes.
        check_copy(&img, &file, None).unwrap();
        assert_eq!(drop_snapshots(&img, &staging.dir, &disks, true).unwrap(), 0);
        assert_eq!(leaks(), Some(0));

        // Never through a name that is something else's file too.
        let theirs = c.root.join("theirs.qcow2");
        for link in [fs::hard_link::<&Path, &Path>, std::os::unix::fs::symlink] {
            fs::rename(&file, &theirs).unwrap();
            link(&theirs, &file).unwrap();
            let e = drop_snapshots(&img, &staging.dir, &disks, true).unwrap_err();
            assert_eq!(e.code, "overlay_corrupt");
            fs::rename(&theirs, &file).unwrap();
            let _ = fs::remove_file(&theirs);
        }
        // And another image beside them is not looked at.
        fs::write(staging.dir.join("backup.qcow2"), b"no image at all").unwrap();
        assert_eq!(drop_snapshots(&img, &staging.dir, &disks, true).unwrap(), 0);

        // Its first refcount says the header is free.
        f.write_all_at(&[0, 0], u64::from_be_bytes(block)).unwrap();
        assert_eq!(check_copy(&img, &file, None).unwrap_err().code, "overlay_corrupt");
        fs::write(&file, b"no image at all").unwrap();
        assert!(drop_snapshots(&img, &staging.dir, &disks, false).is_err());
        assert_eq!(
            create_overlays(&img, &plan, &c.root.join("nowhere")).unwrap_err().code,
            "qemu_img_failed"
        );
    }
}
