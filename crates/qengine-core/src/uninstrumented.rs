//! Whether an instance's own images hold any of QEngine's instrumentation, for
//! a caller that must measure Engine as it is.
//!
//! check_uninstrumented.sh asked this of the rootfs while it was being built.
//! Since then the guest may have run: its /etc is an overlay kept on the data
//! disk, MONTERO also looks for mods there, and a rebuild keeps that disk. So
//! both images are read again here, with debugfs, which opens them read-only,
//! needs no root and replays no journal. What cannot be read, or says that
//! something is decided elsewhere, is unknown and never counts as clean.
//!
//! Nothing read from an image is trusted. debugfs is given inode numbers alone,
//! never a name, and a listing or file that is not exactly as announced ends
//! the reading.

use crate::drive;
use crate::error::{Error, Result};
use crate::ext4::{self, Condition};
use crate::host::Host;
use crate::identity;
use crate::instance::InstanceReport;
use crate::launch;
use crate::session::flock;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// How long the reading of one image may take in all. A rootfs takes seconds.
const DEADLINE: Duration = Duration::from_secs(120);
/// The most output one debugfs run may write, and the largest unit file read.
const MAX_OUTPUT: u64 = 256 << 20;
const MAX_FILE: u64 = 1 << 20;
const MAX_DIRECTORIES: usize = 200_000;

/// Every library a builder preloads, MONTERO's left out. All are in /root.
const SHIPPED: &[&str] = &[
    "alsashim.so",
    "dtshim.so",
    "drmatomic.so",
    "maliwindow.so",
    "mpcsurface.so",
    "qmlrotate.so",
    "qt55vnc.so",
    "quitshim.so",
    "teeshim.so",
];

/// Where systemd takes system units and its own settings from in an image. /lib
/// is a link to /usr/lib on newer firmware, and then counts once.
const UNIT_DIRS: &[&str] = &[
    "/etc/systemd/system",
    "/etc/systemd/system.control",
    "/etc/systemd/system.conf.d",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/usr/lib/systemd/system.conf.d",
    "/lib/systemd/system",
];
const UNIT_FILES: &[&str] = &["/etc/systemd/system.conf", "/usr/lib/systemd/system.conf"];

/// Mounted over or filled at run time, so what an image has there says nothing.
const ELSEWHERE: &[&str] = &[
    "/data", "/dev", "/media", "/mnt", "/proc", "/run", "/sys", "/tmp", "/var",
];

/// The upper layer of the guest's /etc, on the data partition.
const ETC_UPPER: &str = "/system/etc/overlay";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Clean,
    Found,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub what: &'static str,
    pub status: Status,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub found: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the units preload, whoever's it is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preloaded: Vec<Preload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preload {
    pub file: String,
    pub libraries: Vec<String>,
}

impl Check {
    /// Something found outweighs something unknown.
    fn new(what: &'static str, found: Vec<String>, unknown: Vec<String>) -> Check {
        Check {
            what,
            status: match (found.is_empty(), unknown.is_empty()) {
                (false, _) => Status::Found,
                (true, false) => Status::Unknown,
                (true, true) => Status::Clean,
            },
            found,
            reason: (!unknown.is_empty()).then(|| unknown.join("; ")),
            preloaded: Vec::new(),
        }
    }

    fn clean(what: &'static str, note: &str) -> Check {
        Check {
            reason: Some(note.to_string()),
            ..Check::new(what, Vec::new(), Vec::new())
        }
    }
}

type Got<T> = std::result::Result<T, String>;

/// Text from an image, fit to print: control characters out, and not endless.
fn shown(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(200)
        .collect();
    if text.chars().nth(200).is_some() {
        out.push_str("...");
    }
    out
}

/// Whether a name or value speaks of MONTERO or the health collector.
fn names_montero(text: &str) -> bool {
    let t = text.to_lowercase();
    ["montero", "healthcollector", "qengine-health"]
        .iter()
        .any(|w| t.contains(w))
}

// ---- debugfs ---------------------------------------------------------------

/// A directory only this user can enter, removed with the value.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Scratch> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("qengine-inspect-{}-{n}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Scratch(dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    inode: u32,
    mode: u32,
    name: Vec<u8>,
    size: u64,
}

/// `ls -p`: /INODE/MODE/UID/GID/NAME/SIZE/ a line, a directory without a size.
/// A name can hold a newline, which breaks its line, but never a slash, so it
/// cannot pass for another entry.
fn parse_listing(text: &[u8], directory: u32) -> Got<Vec<Entry>> {
    let bad = |line: &[u8]| format!("debugfs listed something unreadable: {}", shown(line));
    let mut out = Vec::new();
    let mut itself = false;
    for line in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let parts: Vec<&[u8]> = line.split(|&b| b == b'/').collect();
        let [b"", inode, mode, _, _, name, size, b""] = parts[..] else {
            return Err(bad(line));
        };
        let word = |b: &[u8]| std::str::from_utf8(b).unwrap_or("").to_string();
        let inode: u32 = word(inode).parse().map_err(|_| bad(line))?;
        let mode = u32::from_str_radix(&word(mode), 8).map_err(|_| bad(line))?;
        if inode == 0 {
            continue;
        }
        if name == b"." {
            itself = inode == directory;
        }
        if name == b"." || name == b".." {
            continue;
        }
        let known = matches!(
            mode & 0o170000,
            0o010000 | 0o020000 | 0o040000 | 0o060000 | 0o100000 | 0o120000 | 0o140000
        );
        if !known || name.is_empty() {
            return Err(bad(line));
        }
        out.push(Entry {
            inode,
            mode,
            name: name.to_vec(),
            size: if size.is_empty() {
                0
            } else {
                word(size).parse().map_err(|_| bad(line))?
            },
        });
    }
    if !itself {
        return Err(format!("debugfs did not list inode {directory} as a directory"));
    }
    Ok(out)
}

/// The target `stat` prints of a link short enough to be kept in its inode.
/// None for a longer one, whose target is its contents.
fn parse_link(text: &[u8], size: u64) -> Option<Vec<u8>> {
    let key = b"\nFast link dest: \"";
    let at = text.windows(key.len()).position(|w| w == key)? + key.len();
    let end = at.checked_add(usize::try_from(size).ok()?)?;
    (text.get(end) == Some(&b'"')).then(|| text[at..end].to_vec())
}

/// Split what debugfs wrote at the commands it echoes. Every one must be there,
/// in order.
fn sections<'a>(mut text: &'a [u8], commands: &[String]) -> Got<Vec<&'a [u8]>> {
    let find = |text: &[u8], mark: &[u8]| {
        (0..text.len()).find(|&i| (i == 0 || text[i - 1] == b'\n') && text[i..].starts_with(mark))
    };
    let mut out: Vec<&[u8]> = Vec::with_capacity(commands.len());
    for (n, c) in commands.iter().enumerate() {
        let mark = format!("debugfs: {c}\n");
        let at = find(text, mark.as_bytes()).ok_or("debugfs stopped before its last command")?;
        if n > 0 {
            out.push(&text[..at]);
        }
        text = &text[at + mark.len()..];
    }
    out.push(text);
    Ok(out)
}

/// One ext4 filesystem, read by debugfs.
struct Reader<'a> {
    debugfs: &'a Path,
    scratch: Scratch,
    /// The image as debugfs is told it: a link of ours, so that no character
    /// of its path means anything, and where in it the filesystem starts.
    image: String,
    until: Instant,
    dumps: usize,
}

impl<'a> Reader<'a> {
    fn open(debugfs: &'a Path, image: &Path, offset: u64) -> Got<Reader<'a>> {
        let failed = |e: io::Error| format!("no scratch directory: {e}");
        let scratch = Scratch::new().map_err(failed)?;
        let image = fs::canonicalize(image).map_err(|e| format!("{}: {e}", image.display()))?;
        std::os::unix::fs::symlink(image, scratch.0.join("image")).map_err(failed)?;
        Ok(Reader {
            debugfs,
            scratch,
            image: if offset == 0 {
                "image".into()
            } else {
                format!("image?offset={offset}")
            },
            until: Instant::now() + DEADLINE,
            dumps: 0,
        })
    }

    /// Run commands in one debugfs and return each one's output. Anything it
    /// says on stderr beside its version is an error it went on after.
    fn run(&self, commands: &[String]) -> Got<Vec<Vec<u8>>> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let dir = &self.scratch.0;
        let failed = |e: io::Error| format!("debugfs could not be run: {e}");
        fs::write(dir.join("commands"), commands.join("\n") + "\n").map_err(failed)?;
        // Into files, so that a long listing cannot fill a pipe.
        let (out, err) = (dir.join("out"), dir.join("err"));
        let mut child = Command::new(self.debugfs)
            .args(["-f", "commands", &self.image])
            .current_dir(dir)
            .env("LC_ALL", "C")
            .env("DEBUGFS_PAGER", "__none__")
            .stdin(Stdio::null())
            .stdout(File::create(&out).map_err(failed)?)
            .stderr(File::create(&err).map_err(failed)?)
            .spawn()
            .map_err(failed)?;
        let status = loop {
            if let Some(s) = child.try_wait().map_err(failed)? {
                break s;
            }
            let long = fs::metadata(&out).is_ok_and(|m| m.len() > MAX_OUTPUT);
            if long || Instant::now() >= self.until {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if long {
                    "the image lists without end"
                } else {
                    "debugfs took too long"
                }
                .into());
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let said = fs::read(&err).map_err(failed)?;
        let complaint = said
            .split(|&b| b == b'\n')
            .find(|l| !l.is_empty() && !(l.starts_with(b"debugfs ") && l.ends_with(b")")));
        if let Some(line) = complaint {
            return Err(format!("debugfs: {}", shown(line)));
        }
        if !status.success() {
            return Err(format!("debugfs ended with {status}"));
        }
        let text = fs::read(&out).map_err(failed)?;
        Ok(sections(&text, commands)?.into_iter().map(<[u8]>::to_vec).collect())
    }

    fn list(&self, directories: &[u32]) -> Got<Vec<Vec<Entry>>> {
        let commands: Vec<String> = directories.iter().map(|i| format!("ls -p <{i}>")).collect();
        let out = self.run(&commands)?;
        out.iter()
            .zip(directories)
            .map(|(text, &d)| parse_listing(text, d))
            .collect()
    }

    /// The contents of files, each as long as its listing said.
    fn contents(&mut self, files: &[(u32, u64)]) -> Got<Vec<Vec<u8>>> {
        let names: Vec<String> = (self.dumps..).take(files.len()).map(|n| format!("f{n}")).collect();
        self.dumps += files.len();
        let commands: Vec<String> = files
            .iter()
            .zip(&names)
            .map(|((i, _), n)| format!("dump <{i}> {n}"))
            .collect();
        self.run(&commands)?;
        let mut out = Vec::new();
        for ((inode, size), name) in files.iter().zip(&names) {
            let path = self.scratch.0.join(name);
            let bytes = fs::read(&path).map_err(|e| format!("inode {inode} could not be read: {e}"))?;
            if bytes.len() as u64 != *size {
                return Err(format!("inode {inode} has {} bytes of {size}", bytes.len()));
            }
            let _ = fs::remove_file(path);
            out.push(bytes);
        }
        Ok(out)
    }

    fn links(&mut self, links: &[(u32, u64)]) -> Got<Vec<Vec<u8>>> {
        let commands: Vec<String> = links.iter().map(|(i, _)| format!("stat <{i}>")).collect();
        let mut out: Vec<Option<Vec<u8>>> = Vec::new();
        for (text, (_, size)) in self.run(&commands)?.iter().zip(links) {
            out.push(parse_link(text, *size));
        }
        let long: Vec<(u32, u64)> = links
            .iter()
            .zip(&out)
            .filter(|(_, t)| t.is_none())
            .map(|(l, _)| *l)
            .collect();
        if let Some((inode, size)) = long.iter().find(|(_, size)| *size > 4096) {
            return Err(format!("link {inode} is {size} bytes long"));
        }
        let mut read = self.contents(&long)?.into_iter();
        Ok(out
            .into_iter()
            .map(|t| t.or_else(|| read.next()).unwrap_or_default())
            .collect())
    }

    /// Everything below a directory, and the directory itself, by the path it
    /// has in the guest.
    fn tree(&mut self, directory: u32, at: &str) -> Got<Tree> {
        let top = Node {
            inode: directory,
            mode: 0o040000,
            size: 0,
            link: None,
        };
        let mut nodes = BTreeMap::from([(at.as_bytes().to_vec(), top)]);
        let mut seen = HashSet::from([directory]);
        let mut level = vec![(at.trim_end_matches('/').as_bytes().to_vec(), directory)];
        while !level.is_empty() {
            let inodes: Vec<u32> = level.iter().map(|(_, i)| *i).collect();
            let mut next = Vec::new();
            for (entries, (parent, _)) in self.list(&inodes)?.into_iter().zip(&level) {
                for e in entries {
                    let mut path = parent.clone();
                    path.push(b'/');
                    path.extend(&e.name);
                    if e.mode & 0o170000 == 0o040000 && seen.insert(e.inode) {
                        next.push((path.clone(), e.inode));
                    }
                    nodes.insert(
                        path,
                        Node {
                            inode: e.inode,
                            mode: e.mode,
                            size: e.size,
                            link: None,
                        },
                    );
                }
            }
            if seen.len() > MAX_DIRECTORIES {
                return Err("the image has too many directories to read".into());
            }
            level = next;
        }
        let mut links: Vec<&mut Node> = nodes.values_mut().filter(|n| n.kind() == 0o120000).collect();
        let wanted: Vec<(u32, u64)> = links.iter().map(|n| (n.inode, n.size)).collect();
        for (node, target) in links.iter_mut().zip(self.links(&wanted)?) {
            node.link = Some(target);
        }
        Ok(Tree { nodes })
    }
}

// ---- the guest's files -----------------------------------------------------

#[derive(Debug, Clone)]
struct Node {
    inode: u32,
    mode: u32,
    size: u64,
    link: Option<Vec<u8>>,
}

impl Node {
    fn kind(&self) -> u32 {
        self.mode & 0o170000
    }

    fn is_file(&self) -> bool {
        self.kind() == 0o100000
    }
}

#[derive(Debug, Default)]
struct Tree {
    nodes: BTreeMap<Vec<u8>, Node>,
}

impl Tree {
    /// What lies below a directory, at any depth.
    fn below<'a>(&'a self, dir: &[u8]) -> impl Iterator<Item = (&'a Vec<u8>, &'a Node)> + use<'a> {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        self.nodes
            .range(prefix.clone()..)
            .take_while(move |(p, _)| p.starts_with(&prefix))
    }
}

/// Which image a file is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Side {
    Rootfs,
    Data,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    At(Side, Vec<u8>),
    /// Nowhere, so nothing is read from it.
    Missing,
    /// Not decided by these images, and why.
    Elsewhere(String),
}

/// The rootfs with the /etc the guest wrote over it. A name the upper layer
/// removed or replaced is still looked at below it, each image being checked by
/// itself; only links are followed through both.
struct View<'a> {
    rootfs: Option<&'a Tree>,
    etc: Option<&'a Tree>,
}

impl View<'_> {
    fn tree(&self, side: Side) -> Option<&Tree> {
        match side {
            Side::Rootfs => self.rootfs,
            Side::Data => self.etc,
        }
    }

    fn node(&self, path: &[u8]) -> Option<(Side, &Node)> {
        let in_tree = |side| Some((side, self.tree(side)?.nodes.get(path)?));
        in_tree(Side::Data).or_else(|| in_tree(Side::Rootfs))
    }

    /// The file or directory a path leads to in the guest.
    fn resolve(&self, path: &[u8]) -> Found {
        let mut left: Vec<Vec<u8>> = path.split(|&b| b == b'/').rev().map(<[u8]>::to_vec).collect();
        let mut at: Vec<u8> = Vec::new();
        let mut side = Side::Rootfs;
        let mut links = 0;
        while let Some(part) = left.pop() {
            match &part[..] {
                b"" | b"." => continue,
                b".." => {
                    at.truncate(at.iter().rposition(|&b| b == b'/').unwrap_or(0));
                    continue;
                }
                _ => {}
            }
            at.push(b'/');
            at.extend(&part);
            if at == b"/dev" && left == [b"null".to_vec()] {
                return Found::Missing;
            }
            if ELSEWHERE.iter().any(|e| e.as_bytes() == at) {
                let rest: Vec<u8> = left.iter().rev().flat_map(|p| [b"/", &p[..]].concat()).collect();
                let whole = [&at[..], &rest].concat();
                return Found::Elsewhere(format!("{} is only there at run time", shown(&whole)));
            }
            let Some((s, node)) = self.node(&at) else {
                return match self.rootfs {
                    Some(_) => Found::Missing,
                    None => Found::Elsewhere(format!("{} is on the rootfs, which was not read", shown(path))),
                };
            };
            side = s;
            // An overlay's whiteout: removed in the guest.
            if s == Side::Data && node.kind() == 0o020000 {
                return Found::Missing;
            }
            if let Some(target) = &node.link {
                links += 1;
                if links > 40 {
                    return Found::Missing;
                }
                let base = if target.starts_with(b"/") {
                    0
                } else {
                    at.iter().rposition(|&b| b == b'/').unwrap_or(0)
                };
                at.truncate(base);
                left.extend(target.split(|&b| b == b'/').rev().map(<[u8]>::to_vec));
            }
        }
        Found::At(side, at)
    }

    /// Where one image keeps units and the manager's settings: its own copies,
    /// whatever another layer has over them.
    fn unit_places(&self, side: Side) -> Vec<Found> {
        let places = UNIT_DIRS.iter().chain(UNIT_FILES).map(|p| p.as_bytes());
        let Some(tree) = self.tree(side) else { return Vec::new() };
        match side {
            Side::Rootfs => {
                let alone = View {
                    rootfs: self.rootfs,
                    etc: None,
                };
                places.map(|p| alone.resolve(p)).collect()
            }
            // The upper layer holds what changed: the place itself, or a link
            // somewhere on the way to it.
            Side::Data => places
                .filter_map(|p| {
                    let ends = (1..=p.len()).filter(|&n| n == p.len() || p[n] == b'/');
                    let link = ends.filter_map(|n| tree.nodes.get(&p[..n])).any(|n| n.link.is_some());
                    if link {
                        return Some(self.resolve(p));
                    }
                    tree.nodes.contains_key(p).then(|| Found::At(side, p.to_vec()))
                })
                .collect(),
        }
    }

    /// The unit files, drop-ins and manager settings one image holds, links
    /// among them followed wherever they lead in the guest.
    fn units(&self, side: Side) -> (BTreeSet<(Side, Vec<u8>)>, Vec<String>) {
        let mut files = BTreeSet::new();
        let mut unknown = Vec::new();
        let mut seen: HashSet<(Side, Vec<u8>)> = HashSet::new();
        let mut places = self.unit_places(side);
        while let Some(place) = places.pop() {
            let (s, at) = match place {
                Found::At(s, at) => (s, at),
                Found::Missing => continue,
                Found::Elsewhere(why) => {
                    unknown.push(why);
                    continue;
                }
            };
            let Some(tree) = self.tree(s) else { continue };
            if !seen.insert((s, at.clone())) {
                continue;
            }
            let own = tree.nodes.get(&at).map(|n| (&at, n));
            for (path, node) in own.into_iter().chain(tree.below(&at)) {
                if node.is_file() {
                    files.insert((s, path.clone()));
                } else if node.link.is_some() {
                    places.push(self.resolve(path));
                }
            }
        }
        (files, unknown)
    }
}

// ---- unit files ------------------------------------------------------------

/// The line without its last backslash when that continues it: one of a pair is
/// a backslash of the value.
fn continued(line: &str) -> Option<&str> {
    let slashes = line.len() - line.trim_end_matches('\\').len();
    (slashes % 2 == 1).then(|| &line[..line.len() - 1])
}

/// A unit file's settings as systemd reads them: continued lines joined, with
/// the comments between them dropped.
fn directives(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut whole = String::new();
    for line in text.lines().chain([""]) {
        if line.trim_start().starts_with(['#', ';']) {
            continue;
        }
        if let Some(more) = continued(line) {
            whole.push_str(more);
            whole.push(' ');
            continue;
        }
        whole.push_str(line);
        if let Some((k, v)) = std::mem::take(&mut whole).split_once('=')
            && !k.trim_start().starts_with('[')
        {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

/// Words split at spaces outside quotes, the quotes taken off.
fn words(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    for c in value.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                started = false;
            }
            (None, c) => word.push(c),
        }
    }
    if started || !word.is_empty() {
        out.push(word);
    }
    out
}

/// The libraries of every LD_PRELOAD= in a setting, which the dynamic linker
/// takes apart at colons and spaces. Inside a shell command only what is up to
/// the next space or quote is its value.
fn preloads(value: &str) -> Vec<String> {
    const KEY: &str = "LD_PRELOAD=";
    let mut out = Vec::new();
    for word in words(value) {
        let mut add = |list: &str| {
            out.extend(
                list.split([':', ' ', '\t'])
                    .filter(|l| !l.is_empty())
                    .map(str::to_string),
            );
        };
        if let Some(list) = word.strip_prefix(KEY) {
            add(list);
            continue;
        }
        for (at, _) in word.match_indices(KEY) {
            let list = word[at + KEY.len()..].trim_start_matches(['"', '\'']);
            add(list.split([' ', '\t', '"', '\'', ';']).next().unwrap_or(""));
        }
    }
    out
}

/// An environment file's assignments, which systemd reads by other rules than a
/// unit's Environment=: one to a line, the value to its end with the space
/// around it dropped and that inside it kept, quotes taken off. Each with its
/// own line.
fn assignments(text: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut whole = String::new();
    for line in text.lines().chain([""]) {
        if whole.is_empty() && line.trim_start().starts_with(['#', ';']) {
            continue;
        }
        if let Some(more) = continued(line) {
            whole.push_str(more);
            continue;
        }
        whole.push_str(line);
        let quotes = |q| whole.matches(q).count() % 2 == 1;
        // A quoted value goes on over the end of the line.
        if (quotes('"') || quotes('\'')) && !line.is_empty() {
            whole.push('\n');
            continue;
        }
        let line = std::mem::take(&mut whole);
        if let Some((k, v)) = line.split_once('=') {
            let value: String = v.trim().chars().filter(|c| !['"', '\'', '\\'].contains(c)).collect();
            out.push((line.trim().to_string(), k.trim().to_string(), value));
        }
    }
    out
}

/// What the units of one image say, as they are read.
#[derive(Debug, Default)]
struct Units {
    found: Vec<String>,
    unknown: Vec<String>,
    preloaded: Vec<Preload>,
    /// Files they take their environment from, to be read next.
    environment: BTreeSet<Vec<u8>>,
}

impl Units {
    fn preload(&mut self, file: &str, libraries: Vec<String>) {
        if libraries.is_empty() {
            return;
        }
        for lib in &libraries {
            if lib.contains(['$', '%']) {
                self.unknown
                    .push(format!("{file} preloads {}, set at run time", shown(lib.as_bytes())));
            } else if !names_montero(lib) && !lib.strip_prefix("/root/").is_some_and(|l| SHIPPED.contains(&l)) {
                self.found.push(format!(
                    "{file} preloads {}, not one of QEngine's shims",
                    shown(lib.as_bytes())
                ));
            }
        }
        self.preloaded.push(Preload {
            file: file.to_string(),
            libraries: libraries.iter().map(|l| shown(l.as_bytes())).collect(),
        });
    }

    fn unit(&mut self, file: &str, text: &str) {
        let mut libraries = Vec::new();
        for (key, value) in directives(text) {
            let sets = matches!(
                key.as_str(),
                "Environment" | "EnvironmentFile" | "PassEnvironment" | "DefaultEnvironment" | "ManagerEnvironment"
            ) || key.starts_with("Exec");
            if key == "UnsetEnvironment" && value.contains("LD_PRELOAD") {
                self.unknown
                    .push(format!("{file} unsets LD_PRELOAD, left to the firmware's launcher"));
            }
            // An upper layer QEngine does not know would hide another /etc.
            if key == "Options"
                && let Some(upper) = value.split(',').find_map(|o| o.trim().strip_prefix("upperdir="))
                && upper.contains("/etc")
                && !upper.ends_with(ETC_UPPER)
            {
                self.unknown
                    .push(format!("{file} keeps /etc's changes in {}", shown(upper.as_bytes())));
            }
            if !sets {
                continue;
            }
            if names_montero(&value) {
                self.found.push(format!("{file}: {key}={}", shown(value.as_bytes())));
            }
            libraries.extend(preloads(&value));
            if key == "EnvironmentFile" {
                let path = value.trim_start_matches('-');
                if path.contains(['%', '*', '?', '[']) {
                    self.unknown
                        .push(format!("{file} reads {}, a pattern", shown(path.as_bytes())));
                } else if path.starts_with('/') {
                    self.environment.insert(path.as_bytes().to_vec());
                } else if !path.is_empty() {
                    // In quotes, or by a name systemd would refuse.
                    self.unknown
                        .push(format!("{file} reads {}, not a plain path", shown(path.as_bytes())));
                }
            }
        }
        self.preload(file, libraries);
    }

    fn environment_file(&mut self, file: &str, text: &str) {
        let mut libraries = Vec::new();
        for (line, key, value) in assignments(text) {
            if names_montero(&line) {
                self.found.push(format!("{file}: {}", shown(line.as_bytes())));
            }
            if key == "LD_PRELOAD" {
                libraries.extend(
                    (value.split([':', ' ', '\t', '\n']))
                        .filter(|l| !l.is_empty())
                        .map(str::to_string),
                );
            } else if key.contains("LD_PRELOAD") || value.contains("LD_PRELOAD=") {
                // Not something systemd sets a preload by, and nothing QEngine
                // writes.
                self.unknown.push(format!(
                    "{file}: {}, which cannot be told apart",
                    shown(line.as_bytes())
                ));
            }
        }
        self.preload(file, libraries);
    }
}

/// A path as it is reported: the guest's own, and on the data disk where it is
/// kept there.
fn place(side: Side, path: &[u8]) -> String {
    match side {
        Side::Rootfs => shown(path),
        Side::Data => format!("{ETC_UPPER}{}", shown(path.strip_prefix(b"/etc").unwrap_or(path))),
    }
}

/// Files that are instrumentation by being there, and a global preload.
fn instrumentation(tree: &Tree, side: Side) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut under: Option<Vec<u8>> = None;
    for (path, node) in &tree.nodes {
        // One line for a directory of mods, not one for each file in it.
        if under.as_ref().is_some_and(|u| path.starts_with(u)) {
            continue;
        }
        let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
        let whiteout = side == Side::Data && node.kind() == 0o020000;
        if names_montero(&String::from_utf8_lossy(name)) && !whiteout {
            out.push(place(side, path));
            let mut dir = path.clone();
            dir.push(b'/');
            under = Some(dir);
        }
    }
    if let Some(n) = tree.nodes.get(&b"/etc/ld.so.preload"[..])
        && (n.link.is_some() || (n.is_file() && n.size > 0))
    {
        out.push(place(side, b"/etc/ld.so.preload"));
    }
    out
}

/// The readers of the images that could be read.
type Readers<'a> = HashMap<Side, Reader<'a>>;

fn read_files(view: &View, readers: &mut Readers, files: &BTreeSet<(Side, Vec<u8>)>) -> Got<Vec<(String, String)>> {
    let mut out = Vec::new();
    for side in [Side::Rootfs, Side::Data] {
        let mine: Vec<&Vec<u8>> = files.iter().filter(|(s, _)| *s == side).map(|(_, p)| p).collect();
        let (Some(tree), Some(reader)) = (view.tree(side), readers.get_mut(&side)) else {
            continue;
        };
        let mut wanted = Vec::new();
        for path in &mine {
            let node = &tree.nodes[*path];
            if node.size > MAX_FILE {
                return Err(format!("{} is too large for a unit", place(side, path)));
            }
            wanted.push((node.inode, node.size));
        }
        for (path, bytes) in mine.iter().zip(reader.contents(&wanted)?) {
            out.push((place(side, path), String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    Ok(out)
}

fn unit_check(what: &'static str, side: Side, view: &View, readers: &mut Readers) -> Check {
    let (files, unknown) = view.units(side);
    let mut units = Units {
        unknown,
        ..Default::default()
    };
    match read_files(view, readers, &files) {
        Ok(texts) => texts.iter().for_each(|(file, text)| units.unit(file, text)),
        Err(why) => units.unknown.push(why),
    }
    let mut environment = BTreeSet::new();
    for path in std::mem::take(&mut units.environment) {
        match view.resolve(&path) {
            Found::At(side, p) if view.node(&p).is_some_and(|(_, n)| n.is_file()) => {
                environment.insert((side, p));
            }
            // systemd reads nothing from a missing file, and starts nothing
            // that needs it.
            Found::At(..) | Found::Missing => {}
            Found::Elsewhere(why) => units.unknown.push(why),
        }
    }
    match read_files(view, readers, &environment) {
        Ok(texts) => texts.iter().for_each(|(file, text)| units.environment_file(file, text)),
        Err(why) => units.unknown.push(why),
    }
    Check {
        preloaded: units.preloaded,
        ..Check::new(what, units.found, units.unknown)
    }
}

// ---- the instance ----------------------------------------------------------

fn manifest_check(report: &InstanceReport) -> Check {
    let (mut found, mut unknown) = (Vec::new(), Vec::new());
    if report.build.montero.as_ref().is_some_and(|m| m.value == "1") {
        found.push("instance.env records MONTERO=1".to_string());
    }
    for p in &report.problems {
        if ["build_unfinished", "rootfs_incomplete"].contains(&p.code) {
            unknown.push(p.message.clone());
        }
    }
    let info = &report.build.build_info;
    let Some(m) = identity::manifest_of(info) else {
        unknown.push(match (info["error"].as_str(), info["note"].as_str()) {
            (Some(e), _) => format!("build-info.json: {e}"),
            (None, note) => note.unwrap_or("build-info.json is not readable").to_string(),
        });
        return Check::new("manifest", found, unknown);
    };
    let f = &m["features"];
    for (what, value) in [
        ("MONTERO", &f["montero"]["effective"]),
        ("the health collector", &f["collector"]["effective"]),
    ] {
        match value.as_bool() {
            Some(true) => found.push(format!("built with {what}")),
            Some(false) => {}
            None => unknown.push(format!("build-info.json does not say whether it was built with {what}")),
        }
    }
    match f["mods"].as_array() {
        Some(mods) if mods.is_empty() => {}
        Some(mods) => found.extend(mods.iter().map(|m| {
            format!(
                "built with the mod {}",
                shown(m["id"].as_str().unwrap_or("?").as_bytes())
            )
        })),
        None => unknown.push("build-info.json does not list its mods".into()),
    }
    match f["health_probes"]["state"].as_str() {
        Some("effective") => found.push("built with health probes".into()),
        Some("not_requested" | "disabled" | "unsupported") => {}
        Some(other) => unknown.push(format!(
            "build-info.json has health probes as {}, which this qengine does not know",
            shown(other.as_bytes())
        )),
        None => unknown.push("build-info.json does not say whether it has health probes".into()),
    }
    Check::new("manifest", found, unknown)
}

fn kernel_check(report: &InstanceReport) -> Check {
    // What instance.env says counts even where this launch would not pass it on.
    let recorded = report
        .config
        .iter()
        .filter(|k| k.key == "KERNEL_EXTRA_ARGS")
        .filter_map(|k| k.value.as_deref());
    let sets = recorded
        .chain([report.launch.kernel_cmdline.as_str()])
        .any(|a| a.contains("systemd.setenv"));
    let unknown = sets.then(|| "the kernel arguments hold systemd.setenv, which sets every unit's environment".into());
    Check::new("kernel_arguments", Vec::new(), unknown.into_iter().collect())
}

fn preload_owner_check(report: &InstanceReport) -> Check {
    let manifest = identity::manifest_of(&report.build.build_info);
    let launcher = manifest.is_some_and(|m| m["build"]["overrides"]["preload_owner"] == "launcher")
        || report.build.plan["preload_owner"] == "launcher"
        || report
            .config
            .iter()
            .any(|k| k.key == "PRELOAD_OWNER" && k.value.as_deref() == Some("launcher"));
    let unknown = launcher.then(|| "the firmware's own launcher decides what Engine preloads".into());
    Check::new("preload_owner", Vec::new(), unknown.into_iter().collect())
}

/// The instance's lock, shared, so nothing writes the images while they are
/// read. A start or build that wants them alone waits or is refused meanwhile,
/// as beside any reader. None when there is no lock file: nothing has run the
/// instance, and inspection does not make one.
fn hold(dir: &Path) -> Got<Option<File>> {
    let path = dir.join(".run.lock");
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // Whoever asks if it is held takes it for a moment.
    let until = Instant::now() + Duration::from_millis(300);
    loop {
        match flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
            Ok(()) => return Ok(Some(file)),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                if Instant::now() >= until {
                    return Err("a session, a build or run_instance.sh is writing the instance's images".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
}

/// The instance as it was from before it was inspected. Taken first, since a
/// push or build that ends between the two would leave the settings of one
/// instance judged with the images of another.
pub struct Held(Got<Option<File>>);

pub fn hold_first(dir: &Path) -> Held {
    Held(hold(dir))
}

/// Changes when anything writes the file, on a host whose launcher takes no lock.
fn stamp(file: &File) -> io::Result<(u64, i64, i64)> {
    let m = file.metadata()?;
    Ok((m.len(), m.mtime(), m.mtime_nsec()))
}

fn open_image(path: &Path) -> Got<File> {
    if !path.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    File::open(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn readable(file: &File, offset: u64) -> Got<bool> {
    match ext4::condition(file, offset).map_err(|e| format!("the superblock could not be read: {e}"))? {
        Condition::Clean => Ok(true),
        Condition::Foreign => Ok(false),
        Condition::NeedsRecovery => {
            Err("the filesystem needs its journal replayed; boot the guest and power it off".into())
        }
        Condition::Unclean => Err("the filesystem was not unmounted cleanly, or has errors".into()),
    }
}

/// Whether a stretch of a file is all zeros. Holes are passed over, where the
/// filesystem says where they are.
fn blank(file: &File, start: u64, size: u64) -> io::Result<bool> {
    let end = start + size;
    let mut at = start;
    let mut buf = vec![0u8; 1 << 20];
    while at < end {
        // SAFETY: lseek on a descriptor this File owns. Reads here say where.
        let next = unsafe { libc::lseek(file.as_raw_fd(), at as libc::off_t, libc::SEEK_DATA) };
        if next >= 0 {
            at = at.max(next as u64);
        } else if io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
            return Ok(true);
        }
        if at >= end {
            break;
        }
        let n = (end - at).min(buf.len() as u64) as usize;
        file.read_exact_at(&mut buf[..n], at)?;
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        at += n as u64;
    }
    Ok(true)
}

fn read_rootfs<'a>(file: &File, path: &Path, debugfs: &'a Path) -> Got<(Tree, Reader<'a>)> {
    if !readable(file, 0)? {
        return Err("not an ext4 filesystem".into());
    }
    let mut reader = Reader::open(debugfs, path, 0)?;
    // The root directory is always inode 2.
    let tree = reader.tree(2, "/")?;
    Ok((tree, reader))
}

/// What the data disk holds of interest.
struct Data<'a> {
    /// MONTERO's default mods directory in /data, and anything like it.
    mods: Vec<String>,
    /// The upper layer as the guest's /etc, empty when it has none yet.
    etc: Tree,
    /// None for a disk no guest has formatted yet.
    reader: Option<Reader<'a>>,
}

fn read_data<'a>(file: &File, path: &Path, debugfs: &'a Path) -> Got<Data<'a>> {
    let failed = |e: io::Error| format!("the disk could not be read: {e}");
    let (start, size) = drive::first_partition(file)
        .map_err(failed)?
        .ok_or("the disk has no GPT with a first partition")?;
    let mut data = Data {
        mods: Vec::new(),
        etc: Tree::default(),
        reader: None,
    };
    if !readable(file, start)? {
        // make_disk.sh leaves it blank and the first boot formats it.
        if !blank(file, start, size).map_err(failed)? {
            return Err("the first partition is neither ext4 nor blank".into());
        }
        return Ok(data);
    }
    let mut reader = Reader::open(debugfs, path, start)?;
    let mut entries = reader.list(&[2])?.remove(0);
    for e in &entries {
        if e.name == b"mods" || names_montero(&String::from_utf8_lossy(&e.name)) {
            data.mods.push(format!("/data/{}", shown(&e.name)));
        }
    }
    let mut steps = ETC_UPPER.split('/').skip(1).peekable();
    while let Some(step) = steps.next() {
        let Some(e) = entries.iter().find(|e| e.name == step.as_bytes()) else {
            break;
        };
        if e.mode & 0o170000 != 0o040000 {
            return Err(format!("{step} on the way to {ETC_UPPER} is not a directory"));
        }
        if steps.peek().is_none() {
            data.etc = reader.tree(e.inode, "/etc")?;
            break;
        }
        entries = reader.list(&[e.inode])?.remove(0);
    }
    data.reader = Some(reader);
    Ok(data)
}

fn image_checks(report: &InstanceReport, host: &dyn Host, held: &Held) -> Vec<Check> {
    let nothing = |why: String| -> Vec<Check> {
        ["rootfs_files", "rootfs_units", "data_files", "data_units"]
            .into_iter()
            .map(|what| Check::new(what, Vec::new(), vec![why.clone()]))
            .collect()
    };
    let Some(debugfs) = launch::e2fs_tool(host, "debugfs") else {
        return nothing("debugfs not found (install e2fsprogs)".into());
    };
    let lock = match &held.0 {
        Ok(l) => l,
        Err(why) => return nothing(why.clone()),
    };
    // Another instance by now, whose lock this is not.
    if let Some(f) = lock
        && !fs::symlink_metadata(report.directory.join(".run.lock")).is_ok_and(|now| {
            f.metadata()
                .is_ok_and(|was| (was.dev(), was.ino()) == (now.dev(), now.ino()))
        })
    {
        return nothing("the instance was replaced while it was looked at".into());
    }
    let image = |role: &str| -> Got<(PathBuf, File)> {
        let disk = report.launch.disks.iter().find(|d| d.role == role);
        let path = PathBuf::from(&disk.ok_or(format!("the instance has no {role} image"))?.path.value);
        let file = open_image(&path)?;
        Ok((path, file))
    };
    let images = [image("rootfs"), image("data")];
    let stamps = || -> Vec<Option<(u64, i64, i64)>> {
        images
            .iter()
            .map(|i| i.as_ref().ok().and_then(|(_, f)| stamp(f).ok()))
            .collect()
    };
    let before = stamps();
    let [root_image, data_image] = &images;
    let rootfs = root_image
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|(p, f)| read_rootfs(f, p, &debugfs));
    let data = data_image
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|(p, f)| read_data(f, p, &debugfs));

    let mut readers: Readers = HashMap::new();
    let mut checks = Vec::new();
    let rootfs = rootfs.map(|(tree, reader)| {
        readers.insert(Side::Rootfs, reader);
        tree
    });
    let data = data.map(|mut d| {
        let formatted = d.reader.take().map(|r| readers.insert(Side::Data, r)).is_some();
        (d, formatted)
    });
    let view = View {
        rootfs: rootfs.as_ref().ok(),
        etc: data.as_ref().ok().map(|(d, _)| &d.etc),
    };
    match &rootfs {
        Ok(tree) => {
            checks.push(Check::new(
                "rootfs_files",
                instrumentation(tree, Side::Rootfs),
                Vec::new(),
            ));
            checks.push(unit_check("rootfs_units", Side::Rootfs, &view, &mut readers));
        }
        Err(why) => {
            for what in ["rootfs_files", "rootfs_units"] {
                checks.push(Check::new(what, Vec::new(), vec![why.clone()]));
            }
        }
    }
    match &data {
        Ok((_, false)) => {
            for what in ["data_files", "data_units"] {
                checks.push(Check::clean(what, "never formatted, so no guest has written to it"));
            }
        }
        Ok((d, true)) => {
            let mut found = d.mods.clone();
            found.extend(instrumentation(&d.etc, Side::Data));
            checks.push(Check::new("data_files", found, Vec::new()));
            checks.push(unit_check("data_units", Side::Data, &view, &mut readers));
        }
        Err(why) => {
            for what in ["data_files", "data_units"] {
                checks.push(Check::new(what, Vec::new(), vec![why.clone()]));
            }
        }
    }

    // With no lock file to hold, one that is there now belongs to a start.
    let started = lock.is_none() && fs::symlink_metadata(report.directory.join(".run.lock")).is_ok();
    if started || stamps() != before {
        for c in &mut checks {
            let why = "the images were in use or changed while they were read".to_string();
            *c = Check {
                preloaded: std::mem::take(&mut c.preloaded),
                ..Check::new(c.what, std::mem::take(&mut c.found), vec![why])
            };
        }
    }
    checks
}

/// Look for instrumentation in an instance: what was built, what it is booted
/// with, and what its images hold now. Writes nothing beside the instance.
pub fn check(report: &InstanceReport, host: &dyn Host, held: &Held) -> Vec<Check> {
    let mut checks = vec![
        manifest_check(report),
        kernel_check(report),
        preload_owner_check(report),
    ];
    checks.extend(image_checks(report, host, held));
    checks
}

/// The checks of an instance that is uninstrumented, or an error that says why
/// it is not or cannot be told.
pub fn require(report: &InstanceReport, host: &dyn Host, held: &Held) -> Result<Value> {
    let checks = check(report, host, held);
    let having = |status: Status| checks.iter().filter(move |c| c.status == status);
    let (verdict, code, what, why): (_, _, _, Vec<String>) = if having(Status::Found).next().is_some() {
        let found = having(Status::Found).flat_map(|c| c.found.clone()).collect();
        ("instrumented", "instance_instrumented", "is instrumented", found)
    } else if having(Status::Unknown).next().is_some() {
        let mut why: Vec<String> = Vec::new();
        for c in having(Status::Unknown) {
            let reason = c.reason.clone().unwrap_or_default();
            // Both checks of an image that could not be read say the same.
            if !why.iter().any(|w| w.ends_with(&reason)) {
                why.push(format!("{}: {reason}", c.what));
            }
        }
        (
            "unknown",
            "instrumentation_unknown",
            "cannot be shown to be uninstrumented",
            why,
        )
    } else {
        return Ok(json!({ "verdict": "uninstrumented", "checks": checks }));
    };
    Err(
        Error::invalid(code, format!("{} {what}: {}", report.name, why.join("; ")))
            .with_details(json!({ "verdict": verdict, "checks": checks })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_are_taken_whole_or_not_at_all() {
        let ok = b"/12/040755/0/0/.//\n/2/040755/0/0/..//\n/13/100644/0/0/a b/7/\n/14/120777/0/0/l/9/\n\n";
        let e = parse_listing(ok, 12).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].inode, &e[0].name[..], e[0].size), (13, &b"a b"[..], 7));
        // Another directory's, or none.
        assert!(parse_listing(ok, 11).is_err());
        assert!(parse_listing(b"", 12).is_err());
        // A name with a newline, posing as the next command.
        let forged = b"/12/040755/0/0/.//\n/13/100644/0/0/a\ndebugfs: ls -p <14>\nb/7/\n";
        assert!(parse_listing(forged, 12).is_err());
        assert!(parse_listing(b"/12/040755/0/0/.//\n/13/000000/0/0/a/7/\n", 12).is_err());
    }

    #[test]
    fn output_is_split_at_every_command() {
        let c = ["ls -p <2>".to_string(), "ls -p <3>".to_string()];
        let s = sections(b"debugfs: ls -p <2>\na\ndebugfs: ls -p <3>\nb\n", &c).unwrap();
        assert_eq!(s, [&b"a\n"[..], b"b\n"]);
        assert!(sections(b"debugfs: ls -p <2>\na\n", &c).is_err());
        assert!(sections(b"debugfs: ls -p <3>\ndebugfs: ls -p <2>\n", &c).is_err());
    }

    #[test]
    fn link_targets_have_their_length() {
        let t = b"Inode: 5   Type: symlink\nFast link dest: \"a\"b\"\n";
        assert_eq!(parse_link(t, 3).unwrap(), b"a\"b");
        assert_eq!(parse_link(t, 1), Some(b"a".to_vec()));
        assert_eq!(parse_link(t, 2), None);
        assert_eq!(parse_link(b"Inode: 5\nEXTENTS:\n", 80), None);
    }

    #[test]
    fn a_blank_partition_is_blank_to_its_end() {
        let d = tempfile::tempdir().unwrap();
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(d.path().join("disk"))
            .unwrap();
        f.set_len(64 << 20).unwrap();
        f.write_all_at(b"header", 0).unwrap();
        let start = 1 << 20;
        assert!(blank(&f, start, (64 << 20) - start).unwrap());
        // Its first MiB was lost and the rest was not.
        f.write_all_at(b"x", 40 << 20).unwrap();
        assert!(!blank(&f, start, (64 << 20) - start).unwrap());
        assert!(blank(&f, start, 20 << 20).unwrap());
    }

    #[test]
    fn unit_settings_and_preloads() {
        let d = directives("[Service]\n# Environment=A=1\nEnvironment = B=2 \\\n; between\n C=3\nExecStart=/bin/x");
        assert_eq!(d[0], ("Environment".into(), "B=2   C=3".into()));
        assert_eq!(d[1], ("ExecStart".into(), "/bin/x".into()));
        assert_eq!(preloads("LD_PRELOAD=/a.so:/b.so X=1"), ["/a.so", "/b.so"]);
        assert_eq!(preloads("\"LD_PRELOAD=/a.so /b.so\" X=1"), ["/a.so", "/b.so"]);
        // A pair of backslashes is one of the value's, and continues nothing.
        let d = directives("Description=x\\\\\nEnvironment=LD_PRELOAD=/x.so\nA=b\\\nc\n");
        assert_eq!(d.len(), 3, "{d:?}");
        assert_eq!(d[1].1, "LD_PRELOAD=/x.so");
        let file = |text: &str| {
            let mut u = Units::default();
            u.environment_file("f", text);
            (
                u.preloaded.iter().flat_map(|p| p.libraries.clone()).collect::<Vec<_>>(),
                u.found.len(),
                u.unknown.len(),
            )
        };
        let both = vec!["/root/dtshim.so".to_string(), "/usr/lib/other.so".into()];
        for text in [
            "LD_PRELOAD=/root/dtshim.so /usr/lib/other.so",
            " LD_PRELOAD = /root/dtshim.so:/usr/lib/other.so ",
            "A=1\n# LD_PRELOAD=/no.so\nLD_PRELOAD='/root/dtshim.so /usr/lib/other.so'\n",
            "LD_PRELOAD=/root/dtshim.so \\\n/usr/lib/other.so\n",
        ] {
            assert_eq!(file(text), (both.clone(), 1, 0), "{text:?}");
        }
        assert_eq!(file("A=b\nLD_LIBRARY_PATH=/x\n"), (vec![], 0, 0));
        assert_eq!(file("export LD_PRELOAD=/x.so\n").2, 1);
        assert_eq!(file("A=it's\nLD_PRELOAD=/x.so\n").2, 1);
        assert_eq!(preloads("LD_PRELOAD='/a.so'"), ["/a.so"]);
        assert_eq!(preloads("/bin/sh -c 'x; LD_PRELOAD=/a.so run /b.so'"), ["/a.so"]);
        assert!(preloads("QENGINE_PRELOAD=/a.so").is_empty());
    }

    fn judge(text: &str) -> Units {
        let mut u = Units::default();
        u.unit("u", text);
        u
    }

    #[test]
    fn units_are_judged() {
        let u = judge("[Service]\n# MONTERO is off\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/quitshim.so\n");
        assert!(u.found.is_empty() && u.unknown.is_empty());
        assert_eq!(u.preloaded[0].libraries, ["/root/dtshim.so", "/root/quitshim.so"]);
        for bad in [
            "Environment=LD_PRELOAD=/root/dtshim.so:/root/montero.so",
            "Environment=\"MONTERO_MODS=/data/mods\"",
            "EnvironmentFile=-/etc/default/montero",
            "ExecStartPre=/root/healthcollector",
            "Environment=LD_PRELOAD=/usr/lib/other.so",
            "Environment=LD_PRELOAD=/tmp/dtshim.so",
        ] {
            assert_eq!(judge(bad).found.len(), 1, "{bad}");
        }
        for unsure in [
            "UnsetEnvironment=LD_PRELOAD",
            "Environment=LD_PRELOAD=${X}",
            "EnvironmentFile=/etc/default/%i",
            "EnvironmentFile=-\"/etc/default/x\"",
            "Options=lowerdir=/etc,upperdir=/data/other/etc,workdir=/data/w",
        ] {
            let u = judge(unsure);
            assert!(u.found.is_empty() && u.unknown.len() == 1, "{unsure}: {u:?}");
        }
        assert!(
            judge("Options=lowerdir=/etc,upperdir=/data/system/etc/overlay")
                .unknown
                .is_empty()
        );
    }

    fn tree(entries: &[(&str, u32, Option<&str>)]) -> Tree {
        let nodes = entries.iter().enumerate().map(|(n, (path, mode, link))| {
            let node = Node {
                inode: n as u32 + 11,
                mode: *mode,
                size: 1,
                link: link.map(|l| l.as_bytes().to_vec()),
            };
            (path.as_bytes().to_vec(), node)
        });
        Tree { nodes: nodes.collect() }
    }

    const DIR: u32 = 0o040755;
    const FILE: u32 = 0o100644;
    const LINK: u32 = 0o120777;

    #[test]
    fn links_are_followed_through_both_images() {
        let rootfs = tree(&[
            ("/", DIR, None),
            ("/etc", DIR, None),
            ("/etc/systemd", DIR, None),
            ("/etc/systemd/system", DIR, None),
            ("/etc/systemd/system/gone.service", FILE, None),
            ("/lib", LINK, Some("usr/lib")),
            ("/loop", LINK, Some("/loop")),
            ("/opt", DIR, None),
            ("/opt/x.service", FILE, None),
            ("/usr", DIR, None),
            ("/usr/lib", DIR, None),
            ("/usr/lib/systemd", DIR, None),
            ("/usr/lib/systemd/system", DIR, None),
            ("/usr/lib/systemd/system/a.service", FILE, None),
        ]);
        let etc = tree(&[
            ("/etc", DIR, None),
            ("/etc/systemd", DIR, None),
            ("/etc/systemd/system", DIR, None),
            ("/etc/systemd/system/gone.service", 0o020000, None),
            ("/etc/systemd/system/masked.service", LINK, Some("/dev/null")),
            ("/etc/systemd/system/x.service", LINK, Some("../../../opt/x.service")),
            ("/etc/systemd/system/y.service", LINK, Some("/data/y.service")),
        ]);
        let v = View {
            rootfs: Some(&rootfs),
            etc: Some(&etc),
        };
        let at = |p: &str| Found::At(Side::Rootfs, p.as_bytes().to_vec());
        assert_eq!(
            v.resolve(b"/lib/systemd/system/a.service"),
            at("/usr/lib/systemd/system/a.service")
        );
        assert_eq!(v.resolve(b"/etc/systemd/system/x.service"), at("/opt/x.service"));
        assert_eq!(v.resolve(b"/etc/systemd/system/gone.service"), Found::Missing);
        assert_eq!(v.resolve(b"/etc/systemd/system/masked.service"), Found::Missing);
        assert_eq!(v.resolve(b"/loop"), Found::Missing);
        assert!(matches!(
            v.resolve(b"/etc/systemd/system/y.service"),
            Found::Elsewhere(_)
        ));

        let (files, unknown) = v.units(Side::Data);
        assert!(files.contains(&(Side::Rootfs, b"/opt/x.service".to_vec())), "{files:?}");
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        // The rootfs's own copy is still the rootfs's to answer for.
        let (files, unknown) = v.units(Side::Rootfs);
        assert!(files.contains(&(Side::Rootfs, b"/etc/systemd/system/gone.service".to_vec())));
        assert!(files.contains(&(Side::Rootfs, b"/usr/lib/systemd/system/a.service".to_vec())));
        assert!(
            files.iter().all(|(s, _)| *s == Side::Rootfs) && unknown.is_empty(),
            "{files:?} {unknown:?}"
        );
    }
}
