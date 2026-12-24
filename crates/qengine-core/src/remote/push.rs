//! Copying an instance to a host.
//!
//! A file is described by the SHA-256 of each of its 1 MiB chunks that is not
//! all zeros. The host compares that with what it has, the instance's images
//! and the parts an earlier push left, and asks only for the rest, so an
//! unchanged file costs one reading there and an interrupted push goes on where
//! it stopped. Holes are never read, sent or written.
//!
//! Nothing of the instance there is touched until every new file is whole and
//! has been read back from the disk. Then new_instance.sh's own marker, .build,
//! makes the instance unstartable for the moment its files are renamed into
//! place, and goes last.

use super::wire::{self, Kind, Sender};
use super::{Host, client};
use crate::compat_record;
use crate::envelope::Envelope;
use crate::envfile::EnvFile;
use crate::error::{Error, Result};
use crate::guest::shell_quote;
use crate::host::RealHost;
use crate::identity;
use crate::instance::{self, Repo, State};
use crate::launch::{self, LaunchPlan, LaunchRequest};
use crate::probe;
use crate::registry::Registry;
use crate::restore::LockMode;
use crate::session::{self, InstanceLock, StartLock, flock, new_id, write_atomic};
use crate::store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CHUNK: u64 = 1 << 20;
/// Holes are kept at this size inside a chunk that has data.
const BLOCK: usize = 4096;
/// A manifest is 50 bytes or so for each MiB of data.
const MAX_MANIFEST: usize = 64 << 20;
/// Beside the instance's other files, what was pushed.
pub const RECORD: &str = "push.json";
/// In place of a build's ID in the marker. No ID has this length.
pub const MARK: &str = "push";

const DISKS: &[(&str, &str)] = &[("rootfs", "ROOTFS_IMG"), ("data", "DATA_IMG"), ("sd", "SD_IMG")];
const KERNELS: &[&str] = &["kernel", "kernel_info", "initrd"];

/// Settings that name things of the machine the instance was made on.
const HOST_KEYS: &[&str] = &["BUILD_DIR", "QEMU_BIN", "QEMU_EXTRA_ARGS", "RENDERNODE"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSpec {
    /// rootfs, data, sd, kernel, kernel_info or initrd.
    pub role: String,
    /// The name kernels keep. Images are named by role.
    pub name: String,
    pub size: u64,
    pub digest: String,
    pub chunks: Chunks,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub instance: String,
    /// instance.env as it is on the source.
    pub env: String,
    pub build_info: Option<String>,
    pub build_id: Option<String>,
    pub source: Value,
    pub files: Vec<FileSpec>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub keep_data: bool,
    pub replace_data: bool,
}

/// Each chunk that is not all zeros: its number and SHA-256.
type Chunks = Vec<(u32, String)>;

/// A name that is safe as a directory and in every file that quotes it.
pub fn check_name(name: &str) -> Result<()> {
    store::check_name(store::What::Layer, name).map_err(|_| {
        Error::invalid(
            "invalid_instance_name",
            format!("{name:?} cannot be pushed; a name is 1 to 64 letters, digits, '.', '_' or '-', starting with a letter or digit"),
        )
    })
}

// ---- chunks ----------------------------------------------------------------

fn seek(f: &File, at: u64, whence: libc::c_int) -> io::Result<Option<u64>> {
    // SAFETY: lseek on a descriptor this File owns.
    let n = unsafe { libc::lseek(f.as_raw_fd(), at as libc::off_t, whence) };
    if n >= 0 {
        return Ok(Some(n as u64));
    }
    let e = io::Error::last_os_error();
    // Past the last data.
    if e.raw_os_error() == Some(libc::ENXIO) {
        Ok(None)
    } else {
        Err(e)
    }
}

fn read_chunk(f: &File, n: u32, size: u64, buf: &mut Vec<u8>) -> io::Result<()> {
    let at = n as u64 * CHUNK;
    buf.resize(CHUNK.min(size - at) as usize, 0);
    f.read_exact_at(buf, at)
}

fn zero(b: &[u8]) -> bool {
    // Eight bytes at a time: a debug build would take minutes otherwise.
    // SAFETY: any bytes are a u64.
    let (a, mid, z) = unsafe { b.align_to::<u64>() };
    a.iter().all(|x| *x == 0) && mid.iter().all(|x| *x == 0) && z.iter().all(|x| *x == 0)
}

fn sha(b: &[u8]) -> String {
    wire::hex(&Sha256::digest(b))
}

/// The chunks of a file that are not all zeros. Holes are skipped unread, where
/// the filesystem says where they are.
fn scan(f: &File, size: u64, tick: &mut dyn FnMut(u64) -> io::Result<()>) -> io::Result<Chunks> {
    let count = u32::try_from(size.div_ceil(CHUNK)).map_err(|_| io::Error::other("the file is too large"))?;
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut n = 0u32;
    while n < count {
        match seek(f, n as u64 * CHUNK, libc::SEEK_DATA) {
            Ok(None) => break,
            Ok(Some(at)) => n = n.max((at / CHUNK) as u32),
            // Not every filesystem knows.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err(e),
        }
        if n >= count {
            break;
        }
        read_chunk(f, n, size, &mut buf)?;
        tick(buf.len() as u64)?;
        if !zero(&buf) {
            out.push((n, sha(&buf)));
        }
        n += 1;
    }
    Ok(out)
}

fn digest(size: u64, chunks: &[(u32, String)]) -> String {
    let mut h = Sha256::new();
    h.update(format!("{size}\n"));
    for (n, d) in chunks {
        h.update(format!("{n} {d}\n"));
    }
    wire::hex(&h.finalize())
}

/// Open a plain file, or what a link names, and never one that could block.
fn open_plain(path: &Path) -> io::Result<(File, u64)> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(io::Error::other("not a plain file"));
    }
    Ok((f, m.len()))
}

// ---- the source's side -----------------------------------------------------

struct Source {
    spec: FileSpec,
    file: File,
}

fn describe(role: &str, path: &Path, done: &mut dyn FnMut(u64) -> io::Result<()>) -> Result<Source> {
    let failed = |e| Error::io("reading", path, e);
    let (file, size) = open_plain(path).map_err(failed)?;
    let chunks = scan(&file, size, done).map_err(failed)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Source {
        spec: FileSpec {
            role: role.into(),
            name,
            size,
            digest: digest(size, &chunks),
            chunks,
        },
        file,
    })
}

fn launch_request(repo: &Repo, caller_env: BTreeMap<String, String>) -> LaunchRequest {
    LaunchRequest {
        repo_root: repo.root.clone(),
        caller_env,
        display: None,
        virgl: None,
        ask_instance_qemu: false,
        session_env: BTreeMap::new(),
        ports: Default::default(),
    }
}

/// Copy an instance of this checkout to a host. The source is locked shared for
/// as long as it takes, so nothing that writes its images runs meanwhile.
pub fn push(repo: &Repo, host: &Host, name: &str, options: Options, say: &mut dyn FnMut(&str)) -> Result<Envelope> {
    let started = Instant::now();
    check_name(name)?;
    if options.keep_data && options.replace_data {
        return Err(Error::invalid(
            "invalid_arguments",
            "--keep-data and --replace-data exclude each other",
        ));
    }
    let registry = Registry::load(Some(&repo.root))?;
    let probe = RealHost::new(false);
    let look = || instance::inspect(repo, &registry, name, &launch_request(repo, BTreeMap::new()), &probe);
    look()?;
    let dir = repo.instance_dir(name)?;
    let lock = InstanceLock::acquire(&dir, LockMode::Shared).map_err(|e| {
        if e.code != "instance_busy" {
            return e;
        }
        let sessions = session::active_for(&session::state_root(repo), &dir);
        Error::conflict(
            "source_busy",
            format!("{name} is in use here by something that writes its images; stop it first"),
        )
        .with_details(json!({ "sessions": sessions }))
    })?;
    // Removed and made again while the lock was waited for: this is the lock of
    // the one that is gone.
    if !lock.is_current(&dir) {
        return Err(Error::conflict(
            "source_busy",
            format!("{name} was replaced while it was being locked; push again"),
        ));
    }
    let report = look()?;
    if report.state != State::Ready {
        let why: Vec<String> = (report.problems.iter().chain(&report.launch.problems))
            .map(|n| n.message.clone())
            .collect();
        return Err(Error::invalid(
            "instance_not_ready",
            format!("{name} is not complete here: {}", why.join("; ")),
        )
        .with_details(json!({ "state": report.state, "problems": why })));
    }

    // The host first: it may be of no use, and hashing takes a while.
    let mut conn = client::Conn::open(host)?;
    // Nothing is read here while the chunks go out, so a connection that has
    // gone dead is noticed by nothing being taken any more.
    conn.tx.give_up_after(wire::STALL);
    let mut paths: Vec<(&str, PathBuf)> = (report.launch.disks.iter())
        .map(|d| (d.role, PathBuf::from(&d.path.value)))
        .collect();
    let kernel = PathBuf::from(&report.launch.kernel.path.value);
    let info = PathBuf::from(format!("{}.info", kernel.display()));
    paths.push(("kernel", kernel));
    if info.is_file() {
        paths.push(("kernel_info", info));
    }
    paths.push(("initrd", PathBuf::from(&report.launch.initrd.path.value)));
    say(&format!("reading {name}"));
    let mut sources = Vec::new();
    for (role, path) in &paths {
        sources.push(describe(role, path, &mut |_| Ok(()))?);
    }
    let read = |f: &str| fs::read_to_string(dir.join(f));
    let env_path = dir.join("instance.env");
    let build = &report.build.build_info;
    let manifest = Manifest {
        instance: name.into(),
        env: read("instance.env").map_err(|e| Error::io("reading", &env_path, e))?,
        build_info: read("build-info.json").ok(),
        build_id: build["build_id"].as_str().map(str::to_string),
        source: identity::runtime_build(),
        files: sources.iter().map(|s| s.spec.clone()).collect(),
    };

    let id = Some(name);
    let lost = |conn: &client::Conn, what: &str| {
        let mut e = conn.lost("may_have_run", None);
        e.message = format!("{} {what}; push again and it goes on from there", e.message);
        e
    };
    conn.request(&json!({ "op": "push", "instance": id, "options": options }))?;
    let body = serde_json::to_vec(&manifest).expect("manifests serialize");
    if conn.tx.pieces(Kind::Manifest, Kind::ManifestEnd, &body).is_err() {
        // It may have refused already, and says why.
        return conn
            .finish(Vec::new())
            .map_err(|_| lost(&conn, "before the copy began"));
    }
    let mut sent = 0u64;
    let mut want: Option<Vec<(usize, Vec<u32>)>> = None;
    loop {
        // While it still asks, what it says is read; the chunks go in between.
        let (kind, payload) = conn.heard().map_err(|_| lost(&conn, "before the copy began"))?;
        match kind {
            Kind::Progress => {
                let v: Value = serde_json::from_slice(&payload).unwrap_or_default();
                if let Some(m) = v["message"].as_str() {
                    say(&client::clean(m));
                }
            }
            Kind::Want if want.is_none() => {
                let v: Vec<(usize, Vec<u32>)> = serde_json::from_slice(&payload).unwrap_or_default();
                let total: u64 = v.iter().map(|(_, c)| c.len() as u64 * CHUNK).sum();
                let mut next = Instant::now() + Duration::from_secs(5);
                let mut buf = Vec::new();
                for (file, chunks) in &v {
                    let Some(s) = sources.get(*file) else { break };
                    for n in chunks {
                        let Ok(i) = s.spec.chunks.binary_search_by_key(n, |c| c.0) else {
                            break;
                        };
                        read_chunk(&s.file, *n, s.spec.size, &mut buf)
                            .map_err(|e| Error::io("reading", Path::new(&s.spec.name), e))?;
                        // Something that takes no lock wrote it, or the kernel
                        // was replaced, which has none.
                        if sha(&buf) != s.spec.chunks[i].1 {
                            return Err(Error::conflict(
                                "source_changed",
                                format!("{} of {name} changed while it was being sent; push again", s.spec.role),
                            ));
                        }
                        let head = [&(*file as u32).to_be_bytes()[..], &n.to_be_bytes()[..]].concat();
                        if conn.tx.send_parts(Kind::Chunk, &[&head, &buf]).is_err() {
                            return conn.finish(Vec::new()).map_err(|_| lost(&conn, "during the copy"));
                        }
                        sent += buf.len() as u64;
                        if Instant::now() >= next {
                            next = Instant::now() + Duration::from_secs(5);
                            say(&format!(
                                "sent {} of {}",
                                store::human_bytes(sent),
                                store::human_bytes(total)
                            ));
                        }
                    }
                }
                want = Some(v);
            }
            Kind::Result => {
                let mut e = conn
                    .finish(payload)
                    .map_err(|_| lost(&conn, "as the copy was being finished"))?;
                if let Some(r) = e.result.as_mut().and_then(Value::as_object_mut) {
                    r.insert("sent_bytes".into(), json!(sent));
                    r.insert("elapsed_ms".into(), json!(started.elapsed().as_millis() as u64));
                }
                return Ok(e);
            }
            _ => return Err(lost(&conn, "by something out of turn")),
        }
    }
}

// ---- the host's side -------------------------------------------------------

pub fn incoming_root(repo: &Repo) -> PathBuf {
    repo.root.join("build/incoming")
}

/// What other pushes under way will still write below this build directory,
/// each counted whole until it is done, as store::reserved_bytes counts copies.
pub fn reserved(build: &Path) -> u64 {
    let mut sum = 0;
    for e in fs::read_dir(build.join("incoming")).into_iter().flatten().flatten() {
        // Only while its push holds it. One that died has written all it will.
        let held = File::open(e.path().join(".lock")).is_ok_and(|f| flock(&f, libc::LOCK_SH | libc::LOCK_NB).is_err());
        if held
            && let Ok(b) = fs::read(e.path().join("space.json"))
            && let Ok(v) = serde_json::from_slice::<Value>(&b)
        {
            sum += v["bytes"].as_u64().unwrap_or(0);
        }
    }
    sum
}

/// What this host last had pushed as an instance's files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Pushed {
    schema_version: u32,
    pushed_at: String,
    source: Value,
    build_id: Option<String>,
    /// By role, the digest as it was pushed. A data disk kept in place of the
    /// source's has its earlier one, or none, so that it still counts as
    /// changed the next time.
    files: BTreeMap<String, Option<String>>,
    /// What a push was about to put in place, written before it did, by role.
    /// Left by one that was cut off in the middle, whose disks no guest has
    /// touched. More than one digest when another was cut off after it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, Vec<String>>,
}

fn private(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::io("creating", dir, e))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn valid(m: &Manifest) -> bool {
    let has = |r: &str| m.files.iter().filter(|f| f.role == r).count();
    let known = |r: &str| DISKS.iter().any(|d| d.0 == r) || KERNELS.contains(&r);
    ["rootfs", "data", "kernel", "initrd"].iter().all(|r| has(r) == 1)
        && m.files.iter().all(|f| {
            known(&f.role)
                && has(&f.role) == 1
                && f.size > 0
                && f.size < 1 << 44
                && f.digest == digest(f.size, &f.chunks)
                && f.chunks.windows(2).all(|w| w[0].0 < w[1].0)
                && f.chunks.last().is_none_or(|c| (c.0 as u64) * CHUNK < f.size)
        })
}

/// A key's value in instance.env, where it stands when it has a line to itself,
/// at the end otherwise: the last assignment is the one that counts.
fn rewrite_env(text: &str, set: &[(&str, String)]) -> Result<String> {
    let parse = |t: &str| {
        EnvFile::parse(t).map_err(|e| {
            Error::invalid("instance_env_unsupported", "instance.env is not one qengine reads")
                .with_details(json!({ "errors": e }))
        })
    };
    let file = parse(text)?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    for (key, value) in set {
        let word = format!("{key}={}", shell_quote(value));
        let at: Vec<_> = file.assignments.iter().filter(|a| a.key == *key).collect();
        match at.as_slice() {
            [a] if file.assignments.iter().filter(|o| o.line == a.line).count() == 1 => {
                lines[a.line - 1] = if a.exported { format!("export {word}") } else { word };
            }
            _ => lines.push(word),
        }
    }
    let out = lines.join("\n") + "\n";
    let now = parse(&out)?;
    if set.iter().any(|(k, v)| now.get(k) != Some(v)) {
        return Err(Error::internal(
            "instance_env_rewrite",
            "instance.env did not take the host's paths",
        ));
    }
    Ok(out)
}

/// What becomes of one of the instance's images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Created,
    Unchanged,
    Replaced,
    /// Changed on the host since it was pushed, and left as it is.
    Kept,
}

struct Target {
    index: usize,
    action: Action,
    changed_on_host: bool,
    /// Where it goes, or is.
    path: PathBuf,
    /// What the host has at that role now, to copy unchanged chunks from.
    current: Option<(File, u64, Chunks)>,
    pushed: Option<String>,
}

/// A file being put together under parts/.
struct Part {
    index: usize,
    path: PathBuf,
    file: File,
    /// Chunks that have data in the part although it is not what they should
    /// have, whose zeros must be written too.
    dirty: Vec<u32>,
    local: Vec<u32>,
    wanted: Vec<u32>,
}

type Next<'a> = dyn FnMut() -> io::Result<(Kind, Vec<u8>)> + 'a;

pub fn receive(repo: &Repo, req: &Value, tx: &Sender, next: &mut Next) -> Result<Value> {
    let started = Instant::now();
    let gone = |_| Error::new(crate::Status::Cancelled, "caller_gone", "the connection ended");
    let mut body = Vec::new();
    loop {
        match next().map_err(gone)? {
            (Kind::Manifest, p) if body.len() + p.len() <= MAX_MANIFEST => body.extend_from_slice(&p),
            (Kind::ManifestEnd, _) => break,
            _ => return Err(Error::invalid("invalid_manifest", "the push's manifest is not one")),
        }
    }
    let manifest: Manifest = serde_json::from_slice(&body)
        .ok()
        .filter(valid)
        .ok_or_else(|| Error::invalid("invalid_manifest", "the push's manifest is not one"))?;
    let options: Options = serde_json::from_value(req["options"].clone()).unwrap_or_default();
    let tell = |m: String| {
        let _ = tx.json(Kind::Progress, &json!({ "message": m }));
    };
    let mut push = Push::prepare(repo, manifest, options, &tell)?;
    let want = push.wanted();
    tx.send(Kind::Want, &serde_json::to_vec(&want).expect("lists serialize"))
        .map_err(gone)?;
    let mut left: usize = want.iter().map(|w| w.1.len()).sum();
    while left > 0 {
        match next().map_err(gone)? {
            (Kind::Chunk, p) => push.chunk(&p)?,
            _ => return Err(Error::invalid("invalid_manifest", "something other than a chunk came")),
        }
        left -= 1;
    }
    let mut v = push.finish(&tell)?;
    v["host_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(v)
}

struct Push<'a> {
    repo: &'a Repo,
    manifest: Manifest,
    dir: PathBuf,
    incoming: PathBuf,
    _incoming_lock: File,
    /// None for an instance this host does not have yet.
    lock: Option<InstanceLock>,
    targets: Vec<Target>,
    kernels: PathBuf,
    /// Whether the kernels are there already, whole.
    kernels_there: bool,
    parts: Vec<Part>,
    env: String,
    before: Pushed,
    unchanged: bool,
    warnings: Vec<String>,
}

/// The instance's settings on the host. One that is there and says nothing this
/// can read would hide which disks are its own.
fn host_env(dir: &Path, name: &str) -> Result<EnvFile> {
    let path = dir.join("instance.env");
    let unread = |why: &str| {
        Error::conflict(
            "instance_env_unreadable",
            format!(
                "instance.env of {name} on the host {why}, so which disks are its own is not known; see to {}",
                dir.display()
            ),
        )
    };
    match fs::read(&path) {
        Ok(b) => {
            let text = String::from_utf8(b).map_err(|_| unread("is not text"))?;
            EnvFile::parse(&text).map_err(|e| unread("is not one qengine reads").with_details(json!({ "errors": e })))
        }
        // A first push that was cut off while publishing, whose images have
        // the names a push gives them, or a directory with nothing in it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let images = fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "img"));
            if images && !dir.join(RECORD).exists() {
                return Err(unread("is missing"));
            }
            Ok(EnvFile::default())
        }
        Err(e) => Err(Error::io("reading", &path, e)),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let id = |p: &Path| fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    id(a).is_some_and(|x| Some(x) == id(b))
}

type Place<'a> = (usize, &'a str, PathBuf, Option<PathBuf>);

/// A name an image is about to get may be another file's: an instance whose
/// data disk is called rootfs.img, or a data.img its settings do not name.
/// Nobody has looked at that one, or it is to be kept.
/// What an interrupted push put there itself is neither.
fn refuse_taken(
    name: &str,
    m: &Manifest,
    targets: &[Target],
    places: &[Place],
    pending: &BTreeMap<String, Vec<String>>,
) -> Result<()> {
    for t in targets
        .iter()
        .filter(|t| matches!(t.action, Action::Created | Action::Replaced))
    {
        if fs::symlink_metadata(&t.path).is_err() {
            continue;
        }
        let is = |now: &Option<PathBuf>| now.as_ref().is_some_and(|p| same_file(p, &t.path));
        let anothers = places.iter().any(|(index, _, _, now)| *index != t.index && is(now));
        let own = places.iter().any(|(index, _, _, now)| *index == t.index && is(now));
        // Read only here, in the one case that needs it: the images were moved
        // into place and the settings, which name another file, were not yet.
        let placed = || {
            pending.get(&m.files[t.index].role).is_some_and(|put| {
                open_plain(&t.path)
                    .and_then(|(f, size)| Ok(digest(size, &scan(&f, size, &mut |_| Ok(()))?)))
                    .is_ok_and(|have| put.contains(&have))
            })
        };
        if anothers || !own && !placed() {
            return Err(Error::conflict(
                "path_taken_on_host",
                format!(
                    "the {} of {name} would replace {} on the host, which is another file by its settings there; move it away or name it in instance.env",
                    m.files[t.index].role,
                    t.path.display()
                ),
            )
            .with_details(json!({ "instance": name, "path": t.path })));
        }
    }
    Ok(())
}

/// Files are moved into place by renaming, which does not cross filesystems.
fn one_filesystem(incoming: &Path, dir: &Path, kernels: &Path) -> Result<()> {
    let dev = |p: &Path| {
        // Of what is not there yet, the directory it will be made in.
        p.ancestors().find_map(|a| fs::metadata(a).ok()).map(|m| m.dev())
    };
    for p in [dir, kernels] {
        if dev(p) != dev(incoming) {
            return Err(Error::unsupported(
                "push_across_filesystems",
                format!(
                    "{} and {} on the host are on different filesystems; keep build/ on one",
                    p.display(),
                    incoming.display()
                ),
            ));
        }
    }
    Ok(())
}

fn verify_failed(what: &str) -> Error {
    Error::internal(
        "copy_damaged",
        format!("{what} does not read back from the host's disk as it was sent; push again"),
    )
}

impl<'a> Push<'a> {
    /// Everything that can refuse, before a byte is asked for.
    fn prepare(repo: &'a Repo, manifest: Manifest, options: Options, tell: &dyn Fn(String)) -> Result<Push<'a>> {
        let name = manifest.instance.clone();
        check_name(&name)?;
        let dir = repo.instance_dir(&name)?;
        let incoming = incoming_root(repo).join(&name);
        private(&incoming)?;
        let incoming_lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(incoming.join(".lock"))
            .map_err(|e| Error::io("opening", &incoming.join(".lock"), e))?;
        // Whoever adds up the space claimed takes it for a moment.
        let until = Instant::now() + Duration::from_millis(300);
        while flock(&incoming_lock, libc::LOCK_EX | libc::LOCK_NB).is_err() {
            if Instant::now() >= until {
                return Err(Error::conflict(
                    "push_busy",
                    format!("another push of {name} to this host is under way"),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Only now: a push that ends removes it.
        private(&incoming.join("parts"))?;

        // The instance, held until the push is over: nothing starts on it, and
        // its data disk cannot change once it was seen unchanged.
        let lock = match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io("reading", &dir, e)),
            Ok(m) if !m.is_dir() => {
                return Err(Error::invalid(
                    "instance_not_directory",
                    format!("{} on the host is not a directory", dir.display()),
                ));
            }
            Ok(_) => {
                let l = InstanceLock::acquire(&dir, LockMode::Exclusive).map_err(|e| {
                    if e.code != "instance_busy" {
                        return e;
                    }
                    let sessions = session::active_for(&session::state_root(repo), &dir);
                    Error::conflict("instance_busy", format!("{name} is in use on the host; stop it first"))
                        .with_details(json!({ "sessions": sessions }))
                })?;
                if !l.is_current(&dir) {
                    return Err(Error::conflict(
                        "instance_busy",
                        format!("{name} changed on the host while it was being locked; try again"),
                    ));
                }
                Some(l)
            }
        };

        let (kernels, kernel_names) = kernel_dir(repo, &manifest)?;
        let old = host_env(&dir, &name)?;
        let before: Pushed = fs::read(dir.join(RECORD))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        // Where each image goes. One the host has keeps its place when it stays.
        let mut set: Vec<(&str, String)> = Vec::new();
        let mut places = Vec::new();
        for (index, f) in manifest.files.iter().enumerate() {
            let Some((role, key)) = DISKS.iter().find(|d| d.0 == f.role) else {
                continue;
            };
            let own = dir.join(format!("{role}.img"));
            let named = old.get(key).filter(|v| !v.is_empty()).map(PathBuf::from);
            // On a disk that is not mounted, say. The instance would lose it
            // without a word when its settings name another.
            if let Some(p) = &named
                && *role != "rootfs"
                && *p != own
                && !p.is_file()
                && !options.replace_data
            {
                return Err(Error::conflict(
                    "disk_missing_on_host",
                    format!(
                        "the {role} of {name} on the host is {}, which is not there; --replace-data puts the one here in its place",
                        p.display()
                    ),
                )
                .with_details(json!({ "instance": name, "disk": role, "path": p })));
            }
            let now = named
                .filter(|p| p.is_file())
                .or_else(|| own.is_file().then(|| own.clone()));
            places.push((index, *key, own, now));
        }
        for (role, key) in [("kernel", "KERNEL_IMG"), ("initrd", "INITRD_IMG")] {
            set.push((key, kernels.join(&kernel_names[role]).display().to_string()));
        }

        // Whether it can run here, by the launch it would get.
        let mut trial = set.clone();
        trial.extend(places.iter().map(|(_, key, own, _)| (*key, own.display().to_string())));
        let env = rewrite_env(&manifest.env, &trial)?;
        let file = EnvFile::parse(&env).unwrap_or_default();
        // With this login's environment, as a start from there gets it.
        let plan = launch::resolve(
            &file,
            &launch_request(repo, std::env::vars().collect()),
            &RealHost::new(true),
        );
        let mut warnings = Vec::new();
        let info: Value = (manifest.build_info.as_deref())
            .and_then(|b| serde_json::from_str(b).ok())
            .unwrap_or_default();
        fits(&plan, info["firmware"]["release"].as_str(), &mut warnings)?;
        for k in HOST_KEYS {
            if file.get(k).is_some_and(|v| !v.is_empty()) {
                warnings.push(format!(
                    "instance.env sets {k}, which was meant for the machine it comes from"
                ));
            }
        }

        // What is there now, and whether a guest here has changed it.
        let mut targets = Vec::new();
        let mut changed = Vec::new();
        for (index, _, own, now) in &places {
            let f = &manifest.files[*index];
            let pushed = before.files.get(&f.role).cloned().flatten();
            let current = match now {
                None => None,
                Some(p) => {
                    tell(format!("reading {} on the host", f.role));
                    let failed = |e| Error::io("reading", p, e);
                    let (file, size) = open_plain(p).map_err(failed)?;
                    let chunks = scan(&file, size, &mut |_| Ok(())).map_err(failed)?;
                    Some((file, size, chunks))
                }
            };
            let have = current.as_ref().map(|(_, size, chunks)| digest(*size, chunks));
            let changed_on_host = have.is_some()
                && have != pushed
                && !(have.as_ref()).is_some_and(|d| before.pending.get(&f.role).is_some_and(|p| p.contains(d)))
                && have.as_ref() != Some(&f.digest);
            let action = match &have {
                None => Action::Created,
                Some(d) if *d == f.digest => Action::Unchanged,
                Some(_) if f.role == "rootfs" || !changed_on_host || options.replace_data => Action::Replaced,
                Some(_) if options.keep_data => Action::Kept,
                Some(_) => {
                    changed.push(f.role.clone());
                    Action::Kept
                }
            };
            let path = match (action, now) {
                (Action::Unchanged | Action::Kept, Some(p)) => p.clone(),
                _ => own.clone(),
            };
            targets.push(Target {
                index: *index,
                action,
                changed_on_host,
                path,
                current,
                pushed,
            });
        }
        if !changed.is_empty() {
            return Err(Error::conflict(
                "data_changed_on_host",
                format!(
                    "the {} of {name} changed on the host since it was pushed; --keep-data keeps it, --replace-data overwrites it",
                    changed.join(" and ")
                ),
            )
            .with_details(json!({ "instance": name, "disks": changed })));
        }
        refuse_taken(&name, &manifest, &targets, &places, &before.pending)?;
        one_filesystem(&incoming, &dir, &kernels)?;
        for t in &targets {
            let f = &manifest.files[t.index];
            let key = DISKS.iter().find(|d| d.0 == f.role).expect("a disk").1;
            set.push((key, t.path.display().to_string()));
        }
        let env = rewrite_env(&manifest.env, &set)?;

        let kernels_there = kernels_whole(&kernels, &manifest);
        let same_text = |file: &str, want: Option<&str>| fs::read_to_string(dir.join(file)).ok().as_deref() == want;
        let unchanged = lock.is_some()
            && kernels_there
            && targets
                .iter()
                .all(|t| matches!(t.action, Action::Unchanged | Action::Kept))
            && same_text("instance.env", Some(&env))
            && same_text("build-info.json", manifest.build_info.as_deref())
            && dir.join(".rootfs.complete").exists()
            && dir.join(RECORD).exists()
            && before.pending.is_empty()
            && !dir.join(".build").exists();
        if !unchanged && lock.is_some() {
            // Without settings there is no telling which images they were made
            // over, so any counts.
            let base = if dir.join("instance.env").exists() {
                let old_plan = launch::resolve(&old, &launch_request(repo, BTreeMap::new()), &RealHost::new(false));
                Some(compat_record::base_now(&old_plan, None)?)
            } else {
                None
            };
            store::dependents(repo, &name, base.as_ref())?.refuse(
                &name,
                "they were made over the images there and would be of no use after a push; remove them first",
            )?;
        }

        let mut p = Push {
            repo,
            dir,
            incoming,
            _incoming_lock: incoming_lock,
            lock,
            targets,
            kernels,
            kernels_there,
            parts: Vec::new(),
            env,
            before,
            unchanged,
            warnings,
            manifest,
        };
        if !unchanged {
            p.open_parts()?;
            p.claim_space()?;
            p.copy_local(tell)?;
        }
        Ok(p)
    }

    /// Open a part for each file that is to be written, see what an earlier
    /// push got of it, and drop what belongs to no file of this one.
    fn open_parts(&mut self) -> Result<()> {
        let dir = self.incoming.join("parts");
        let needed: Vec<usize> = (self.targets.iter())
            .filter(|t| matches!(t.action, Action::Created | Action::Replaced))
            .map(|t| t.index)
            .chain(
                (0..self.manifest.files.len())
                    .filter(|i| !self.kernels_there && KERNELS.contains(&self.manifest.files[*i].role.as_str())),
            )
            .collect();
        for e in fs::read_dir(&dir).map_err(|e| Error::io("listing", &dir, e))?.flatten() {
            let keep = needed
                .iter()
                .any(|i| e.file_name().to_str() == Some(self.manifest.files[*i].role.as_str()));
            // More than one name means it is somebody's file already.
            let own = fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file() && m.nlink() == 1);
            if !keep || !own {
                fs::remove_file(e.path()).map_err(|x| Error::io("removing", &e.path(), x))?;
            }
        }
        for index in needed {
            let f = &self.manifest.files[index];
            let path = dir.join(&f.role);
            let failed = |e| Error::io("writing", &path, e);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .map_err(failed)?;
            file.set_len(f.size).map_err(failed)?;
            let have: BTreeMap<u32, String> = scan(&file, f.size, &mut |_| Ok(()))
                .map_err(failed)?
                .into_iter()
                .collect();
            let should: BTreeMap<u32, &String> = f.chunks.iter().map(|(n, d)| (*n, d)).collect();
            // Of an earlier source: zeros now.
            for n in have.keys().filter(|n| !should.contains_key(n)) {
                write_chunk(
                    &file,
                    *n,
                    &vec![0; CHUNK.min(f.size - *n as u64 * CHUNK) as usize],
                    true,
                )
                .map_err(failed)?;
            }
            let current: BTreeMap<u32, &String> = (self.targets.iter())
                .find(|t| t.index == index)
                .and_then(|t| t.current.as_ref())
                .map(|(_, _, c)| c.iter().map(|(n, d)| (*n, d)).collect())
                .unwrap_or_default();
            let (mut local, mut wanted) = (Vec::new(), Vec::new());
            for (n, d) in &should {
                if have.get(n) == Some(d) {
                    continue;
                }
                if current.get(n) == Some(d) {
                    &mut local
                } else {
                    &mut wanted
                }
                .push(*n);
            }
            self.parts.push(Part {
                index,
                path,
                file,
                dirty: have.keys().copied().collect(),
                local,
                wanted,
            });
        }
        Ok(())
    }

    /// See that what is still to be written fits, and say so to whoever asks
    /// next. Under the start lock, like every other copy, so that two cannot
    /// count on the same bytes.
    fn claim_space(&self) -> Result<()> {
        let bytes: u64 = (self.parts.iter())
            .map(|p| (p.local.len() + p.wanted.len()) as u64 * CHUNK)
            .sum();
        let _claiming = StartLock::acquire()?;
        let free = store::free_bytes(&self.incoming)?;
        // This push's own claim is an earlier one's, and not counted: the lock
        // on it is held by this process through another descriptor.
        let _ = fs::remove_file(self.incoming.join("space.json"));
        let others = store::reserved_bytes(&session::state_root(self.repo), &self.incoming);
        let needed = bytes + store::MARGIN;
        let available = free.saturating_sub(others);
        if needed > available {
            return Err(Error::conflict(
                "insufficient_space",
                format!(
                    "{} needs {} on the host beside what is there, and {} is free",
                    self.manifest.instance,
                    store::human_bytes(needed),
                    store::human_bytes(available)
                ),
            )
            .with_details(json!({ "needed_bytes": needed, "available_bytes": available })));
        }
        write_atomic(
            &self.incoming.join("space.json"),
            json!({ "bytes": bytes }).to_string().as_bytes(),
        )
    }

    /// Take over the chunks the current image has, so that a rebuilt rootfs
    /// sends only what differs.
    fn copy_local(&mut self, tell: &dyn Fn(String)) -> Result<()> {
        let mut buf = Vec::new();
        for p in &mut self.parts {
            let Some((from, size, _)) = (self.targets.iter())
                .find(|t| t.index == p.index)
                .and_then(|t| t.current.as_ref())
                .filter(|_| !p.local.is_empty())
            else {
                continue;
            };
            let f = &self.manifest.files[p.index];
            tell(format!("copying what {} shares with the one on the host", f.role));
            for n in std::mem::take(&mut p.local) {
                read_chunk(from, n, *size, &mut buf).map_err(|e| Error::io("reading", &p.path, e))?;
                let i = f.chunks.binary_search_by_key(&n, |c| c.0).expect("one of them");
                // A last chunk of another length, or a disk that reads
                // differently the second time.
                if sha(&buf) != f.chunks[i].1 {
                    p.wanted.push(n);
                    continue;
                }
                write_chunk(&p.file, n, &buf, p.dirty.binary_search(&n).is_ok())
                    .map_err(|e| Error::io("writing", &p.path, e))?;
            }
            p.wanted.sort_unstable();
        }
        Ok(())
    }

    fn wanted(&self) -> Vec<(usize, Vec<u32>)> {
        self.parts.iter().map(|p| (p.index, p.wanted.clone())).collect()
    }

    fn chunk(&mut self, payload: &[u8]) -> Result<()> {
        let bad = || Error::invalid("invalid_manifest", "a chunk that was not asked for");
        let (head, data) = payload.split_at_checked(8).ok_or_else(bad)?;
        let index = u32::from_be_bytes(head[..4].try_into().expect("four")) as usize;
        let n = u32::from_be_bytes(head[4..].try_into().expect("four"));
        let p = self.parts.iter().find(|p| p.index == index).ok_or_else(bad)?;
        let f = &self.manifest.files[index];
        let i = f.chunks.binary_search_by_key(&n, |c| c.0).map_err(|_| bad())?;
        if data.len() as u64 != CHUNK.min(f.size - n as u64 * CHUNK) || sha(data) != f.chunks[i].1 {
            return Err(Error::transport(
                "copy_damaged",
                format!("a piece of {} arrived damaged; push again", f.role),
            ));
        }
        write_chunk(&p.file, n, data, p.dirty.binary_search(&n).is_ok()).map_err(|e| Error::io("writing", &p.path, e))
    }

    fn report(&self, action: &str) -> Value {
        let files: Vec<Value> = (self.manifest.files.iter().enumerate())
            .map(|(i, f)| {
                let part = self.parts.iter().find(|p| p.index == i);
                let target = self.targets.iter().find(|t| t.index == i);
                json!({
                    "role": f.role,
                    "size": f.size,
                    "data_bytes": f.chunks.len() as u64 * CHUNK.min(f.size),
                    "digest": f.digest,
                    "sent_chunks": part.map_or(0, |p| p.wanted.len()),
                    "path": match target {
                        Some(t) => t.path.clone(),
                        None => self.kernels.join(kernel_name(&self.manifest, &f.role)),
                    },
                    "action": match target {
                        Some(t) => json!(t.action),
                        None if self.kernels_there => json!(Action::Unchanged),
                        None => json!(Action::Created),
                    },
                    "changed_on_host": target.is_some_and(|t| t.changed_on_host),
                })
            })
            .collect();
        json!({
            "instance": self.manifest.instance,
            "directory": self.dir,
            "action": action,
            "build_id": self.manifest.build_id,
            "files": files,
            "warnings": self.warnings,
        })
    }

    /// Read everything back from the disk, then put it in place.
    fn finish(mut self, tell: &dyn Fn(String)) -> Result<Value> {
        if self.unchanged {
            self.clear();
            return Ok(self.report("unchanged"));
        }
        for p in &self.parts {
            let f = &self.manifest.files[p.index];
            tell(format!("checking {} on the host's disk", f.role));
            let failed = |e| Error::io("reading back", &p.path, e);
            p.file.sync_all().map_err(|e| Error::io("writing", &p.path, e))?;
            drop_cache(&p.file);
            let chunks = scan(&p.file, f.size, &mut |_| Ok(())).map_err(failed)?;
            if digest(f.size, &chunks) != f.digest {
                return Err(verify_failed(&f.role));
            }
        }
        let created = self.lock.is_none();
        self.publish()?;
        self.clear();
        Ok(self.report(if created { "created" } else { "updated" }))
    }

    fn publish(&mut self) -> Result<()> {
        let parts_dir = self.incoming.join("parts");
        if !self.kernels_there {
            // Under the start lock, since another instance's push may bring the
            // same ones at this moment.
            let _one = StartLock::acquire()?;
            let all = self.repo.root.join("build/kernels");
            // Of a push that died here, since the lock is held for all of it.
            for e in fs::read_dir(&all).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with(".new-") {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
            let new = all.join(format!(".new-{}", new_id()?));
            private(&new)?;
            let mut moved = Vec::new();
            for f in self
                .manifest
                .files
                .iter()
                .filter(|f| KERNELS.contains(&f.role.as_str()))
            {
                let name = kernel_name(&self.manifest, &f.role);
                let to = new.join(&name);
                fs::rename(parts_dir.join(&f.role), &to).map_err(|e| Error::io("moving", &to, e))?;
                moved.push((to, self.kernels.join(name)));
            }
            sync_dir(&new).map_err(|e| Error::io("writing", &new, e))?;
            if fs::rename(&new, &self.kernels).is_err() {
                // There, and damaged: each file is replaced by a whole one.
                for (from, to) in moved {
                    fs::rename(&from, &to).map_err(|e| Error::io("replacing", &to, e))?;
                }
                let _ = fs::remove_dir(&new);
                sync_dir(&self.kernels).map_err(|e| Error::io("writing", &self.kernels, e))?;
            }
            sync_dir(&all).map_err(|e| Error::io("writing", &all, e))?;
        }

        let dir = self.dir.clone();
        let failed = |e| Error::io("writing", &dir, e);
        if self.lock.is_none() {
            // A directory without instance.env is no instance to anything. One
            // that has come since was looked at by nobody.
            private(&self.repo.instances_dir())?;
            DirBuilder::new().mode(0o700).create(&dir).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Error::conflict(
                        "instance_busy",
                        format!(
                            "an instance called {} was made on the host while this one was being sent; push again to see what that would replace",
                            self.manifest.instance
                        ),
                    )
                } else {
                    failed(e)
                }
            })?;
            self.lock = Some(InstanceLock::acquire(&dir, LockMode::Exclusive)?);
        }
        let marker = dir.join(".build");
        fs::write(&marker, format!("BUILD_ID={MARK}\n"))
            .and_then(|_| File::open(&marker)?.sync_all())
            .and_then(|_| sync_dir(&dir))
            .map_err(failed)?;
        for t in self
            .targets
            .iter()
            .filter(|t| matches!(t.action, Action::Created | Action::Replaced))
        {
            let f = &self.manifest.files[t.index];
            let put = self.before.pending.entry(f.role.clone()).or_default();
            if !put.contains(&f.digest) {
                put.push(f.digest.clone());
            }
        }
        self.record()?;
        for t in self
            .targets
            .iter()
            .filter(|t| matches!(t.action, Action::Created | Action::Replaced))
        {
            let from = parts_dir.join(&self.manifest.files[t.index].role);
            fs::rename(&from, &t.path).map_err(|e| Error::io("moving into place", &t.path, e))?;
        }
        match &self.manifest.build_info {
            Some(b) => write_atomic(&dir.join("build-info.json"), b.as_bytes())?,
            None => {
                let _ = fs::remove_file(dir.join("build-info.json"));
            }
        }
        let files = (self.targets.iter())
            .map(|t| {
                let f = &self.manifest.files[t.index];
                let d = if t.action == Action::Kept {
                    t.pushed.clone()
                } else {
                    Some(f.digest.clone())
                };
                (f.role.clone(), d)
            })
            .collect();
        self.before = Pushed {
            schema_version: 1,
            pushed_at: session::now(),
            source: self.manifest.source.clone(),
            build_id: self.manifest.build_id.clone(),
            files,
            pending: BTreeMap::new(),
        };
        // The settings before the record that clears `pending`: a cut between the
        // two leaves settings that name the images just put there, and a record
        // that still knows them for this push's.
        write_atomic(&dir.join("instance.env"), self.env.as_bytes())?;
        self.record()?;
        File::create(dir.join(".rootfs.complete"))
            .and_then(|f| f.sync_all())
            .and_then(|_| sync_dir(&dir))
            .and_then(|_| fs::remove_file(&marker))
            .and_then(|_| sync_dir(&dir))
            .map_err(failed)
    }

    fn record(&self) -> Result<()> {
        write_atomic(
            &self.dir.join(RECORD),
            &serde_json::to_vec_pretty(&self.before).expect("records serialize"),
        )
    }

    /// Nothing of a finished push stays but its lock file, which another may be
    /// waiting to open.
    fn clear(&self) {
        let _ = fs::remove_dir_all(self.incoming.join("parts"));
        let _ = fs::remove_file(self.incoming.join("space.json"));
    }
}

fn write_chunk(f: &File, n: u32, data: &[u8], over: bool) -> io::Result<()> {
    let at = n as u64 * CHUNK;
    if over {
        return f.write_all_at(data, at);
    }
    for (i, b) in data.chunks(BLOCK).enumerate() {
        if !zero(b) {
            f.write_all_at(b, at + (i * BLOCK) as u64)?;
        }
    }
    Ok(())
}

/// Have the next reading come from the disk and not from memory. Without the
/// call it is only a reading.
fn drop_cache(f: &File) {
    #[cfg(target_os = "linux")]
    // SAFETY: advice about a descriptor this File owns.
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: as above.
    unsafe {
        libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1);
    }
}

/// The name a kernel's file gets: its own when that is plain, or its role's. The
/// launcher looks for the .info by the kernel's name, so that one follows it.
fn kernel_name(m: &Manifest, role: &str) -> String {
    let of = |role: &str| {
        (m.files.iter().find(|f| f.role == role))
            .map(|f| f.name.as_str())
            .filter(|n| store::check_name(store::What::Layer, n).is_ok())
            .unwrap_or(role)
            .to_string()
    };
    match role {
        "kernel_info" => format!("{}.info", of("kernel")),
        _ => of(role),
    }
}

/// build/kernels/DIGEST for these three, and the names in it by role.
fn kernel_dir(repo: &Repo, m: &Manifest) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let mut h = Sha256::new();
    let mut names = BTreeMap::new();
    for role in KERNELS {
        if let Some(f) = m.files.iter().find(|f| f.role == *role) {
            let name = kernel_name(m, role);
            h.update(format!("{role} {name} {}\n", f.digest));
            names.insert(role.to_string(), name);
        }
    }
    let distinct = names.values().collect::<std::collections::BTreeSet<_>>().len() == names.len();
    if !distinct {
        return Err(Error::invalid(
            "invalid_manifest",
            "the kernel's files have names that do not go together",
        ));
    }
    let id = wire::hex(&h.finalize());
    Ok((repo.root.join("build/kernels").join(&id[..16]), names))
}

fn kernels_whole(dir: &Path, m: &Manifest) -> bool {
    m.files.iter().filter(|f| KERNELS.contains(&f.role.as_str())).all(|f| {
        open_plain(&dir.join(kernel_name(m, &f.role)))
            .and_then(|(file, size)| Ok((size, scan(&file, size, &mut |_| Ok(()))?)))
            .is_ok_and(|(size, chunks)| digest(size, &chunks) == f.digest)
    })
}

/// Whether this host can run the instance by the launch it would get here.
fn fits(plan: &LaunchPlan, release: Option<&str>, warnings: &mut Vec<String>) -> Result<()> {
    let host = RealHost::new(true);
    let q = &plan.qemu;
    let start = probe::guest_starts(q, &host, probe::START_DEADLINE);
    judge_fit(
        plan,
        release,
        &start,
        probe::has_lse(&host),
        probe::memory_bytes(&host),
        warnings,
    )
}

/// `fits`, on what was found out.
fn judge_fit(
    plan: &LaunchPlan,
    release: Option<&str>,
    start: &probe::Start,
    lse: Option<bool>,
    ram: Option<u64>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let q = &plan.qemu;
    let (arch, accel) = (plan.arch.value.as_str(), q.accel.value.as_str());
    let refuse = |why: String| {
        Err(
            Error::unsupported("instance_unsupported_on_host", why).with_details(json!({
                "arch": arch,
                "accel": accel,
                "cpu": q.cpu.value,
                "qemu_version": start.qemu_version,
                "starts": start.starts,
                "reason": start.reason,
            })),
        )
    };
    if !start.starts {
        return refuse(format!(
            "QEMU does not start on the host for this {arch} guest with {accel}: {}",
            start.reason.as_deref().unwrap_or("it does not say why")
        ));
    }
    // ACCEL may carry options, tcg,thread=multi.
    if accel.split(',').next() != Some("tcg") && probe::needs_lse(&plan.device.value, arch, release) == Some(true) {
        match lse {
            Some(false) => {
                return refuse(
                    "the guest would start on the host and its application would not: it uses LSE atomics, which this CPU lacks"
                        .into(),
                );
            }
            None => warnings.push("whether the host's CPU has the LSE atomics this guest uses is not known".into()),
            Some(true) => {}
        }
    }
    if let (Some(mem), Some(ram)) = (mem_bytes(&q.mem.value), ram)
        && mem > ram / 10 * 9
    {
        warnings.push(format!(
            "the guest gets {} of memory and the host has {}",
            store::human_bytes(mem),
            store::human_bytes(ram)
        ));
    }
    Ok(())
}

/// QEMU's -m as MEM gives it: megabytes unless a suffix says otherwise.
fn mem_bytes(v: &str) -> Option<u64> {
    let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let shift = match &v[digits.len()..] {
        "" | "M" | "m" => 20,
        "G" | "g" => 30,
        "K" | "k" => 10,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sparse(path: &Path, size: u64, at: &[(u64, &[u8])]) {
        let f = File::create(path).unwrap();
        f.set_len(size).unwrap();
        for (o, b) in at {
            f.write_all_at(b, *o).unwrap();
        }
    }

    #[test]
    fn what_a_host_can_run() {
        let env = |arch: &str| EnvFile::parse(&format!("DEVICE=engine\nARCH={arch}\nMEM=2048\n")).unwrap();
        let plan = |arch: &str| {
            let host = crate::host::FixedHost::default();
            let mut p = launch::resolve(&env(arch), &LaunchRequest::default(), &host);
            p.qemu.accel.value = "kvm".into();
            p
        };
        let start = |starts| probe::Start {
            starts,
            qemu_version: None,
            reason: (!starts).then(|| "no kvm".to_string()),
        };
        let mut w = Vec::new();
        let mut fit = |arch, release, starts, lse, ram| {
            judge_fit(&plan(arch), release, &start(starts), lse, ram, &mut w).map_err(|e| e.code)
        };
        let gb = Some(4 << 30);
        assert!(fit("armhf", None, true, Some(false), gb).is_ok());
        let no = Err("instance_unsupported_on_host".to_string());
        assert_eq!(fit("armhf", None, false, Some(true), gb), no);
        assert_eq!(fit("arm64", Some("5.4.0"), true, Some(false), gb), no);
        assert_eq!(fit("arm64", None, true, Some(false), gb), no);
        assert!(fit("arm64", Some("5.4.0"), true, Some(true), Some(16 << 30)).is_ok());
        assert!(fit("armhf", None, true, None, Some(2 << 30)).is_ok());
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(mem_bytes("2G"), Some(2 << 30));
        assert_eq!(mem_bytes("512"), Some(512 << 20));
        assert_eq!(mem_bytes("x"), None);
    }

    #[test]
    fn a_description_does_not_depend_on_holes() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        let size = 5 * CHUNK + 100;
        sparse(&a, size, &[(CHUNK + 7, b"x"), (size - 1, b"y")]);
        let mut full = vec![0u8; size as usize];
        full[CHUNK as usize + 7] = b'x';
        full[size as usize - 1] = b'y';
        fs::write(&b, &full).unwrap();
        let (a, b) = (
            describe("data", &a, &mut |_| Ok(())).unwrap().spec,
            describe("data", &b, &mut |_| Ok(())).unwrap().spec,
        );
        assert_eq!(a.digest, b.digest);
        assert_eq!(a.chunks.iter().map(|c| c.0).collect::<Vec<_>>(), [1, 5]);
        // Another length is another file, whatever is in it.
        assert_ne!(digest(size, &a.chunks), digest(size + 1, &a.chunks));
    }

    #[test]
    fn env_paths_are_rewritten_as_bash_would_read_them() {
        let set = [("DATA_IMG", "/h/it's/data.img".to_string())];
        let e = rewrite_env("A=1\nDATA_IMG='/x y/d.img' \nB=2", &set).unwrap();
        assert_eq!(e, "A=1\nDATA_IMG='/h/it'\\''s/data.img'\nB=2\n");
        // Its line has another key, which must survive.
        let e = rewrite_env("export A=1 DATA_IMG=/x\nB=2\n", &set).unwrap();
        assert!(e.starts_with("export A=1 DATA_IMG=/x\nB=2\nDATA_IMG="), "{e}");
        // Twice: the last one counts.
        let e = rewrite_env("DATA_IMG=/x\nDATA_IMG=/y\n", &set).unwrap();
        assert_eq!(EnvFile::parse(&e).unwrap().get("DATA_IMG"), Some("/h/it's/data.img"));
        assert_eq!(
            rewrite_env("export DATA_IMG=/x\n", &[("DATA_IMG", "/h/d".into())]).unwrap(),
            "export DATA_IMG=/h/d\n"
        );
        assert!(rewrite_env("DATA_IMG=$(id)\n", &set).is_err());
    }

    #[test]
    fn a_kernels_info_keeps_beside_it() {
        let file = |role: &str, name: &str| FileSpec {
            role: role.into(),
            name: name.into(),
            size: 0,
            digest: "0".repeat(64),
            chunks: Vec::new(),
        };
        for (kernel, want) in [
            ("vmlinuz-generic-armhf", "vmlinuz-generic-armhf"),
            ("my~kernel", "kernel"),
        ] {
            let m = Manifest {
                instance: "a".into(),
                env: String::new(),
                build_info: None,
                build_id: None,
                source: Value::Null,
                files: vec![
                    file("kernel", kernel),
                    file("kernel_info", &format!("{kernel}.info")),
                    file("initrd", "initrd.img"),
                ],
            };
            let (_, names) = kernel_dir(&Repo { root: "/x".into() }, &m).unwrap();
            assert_eq!(names["kernel"], want);
            assert_eq!(names["kernel_info"], format!("{want}.info"));
        }
    }

    #[test]
    fn names() {
        for bad in ["", ".x", "a b", "../x", "a/b", "$(id)", "-x", "a\n"] {
            assert_eq!(check_name(bad).unwrap_err().code, "invalid_instance_name");
        }
        check_name("api-remote-jp07_5.3").unwrap();
    }
}
