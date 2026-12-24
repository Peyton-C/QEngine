//! Drives: raw images of the user's that are attached to a guest for one run.
//!
//! A drive is not QEngine's file, so everything that could spoil it, or let the
//! guest reach something else through its name, is refused before anything is
//! made. The image is opened once and every question is asked of that
//! descriptor, which also carries the lock and is inherited by QEMU. QEMU opens
//! the path again by itself, so confirm_open looks at what it really has open
//! before the guest runs.
//!
//! The partition table and the filesystems are read here rather than by blkid,
//! which macOS lacks. An image's bytes are whatever its last user put there:
//! every size, offset and link in them is checked before it is followed, and
//! nothing is allocated by one.

use crate::compat_record::Mismatch;
use crate::error::{Error, Result};
use crate::firmware::hex;
use crate::guest::shell_quote;
use crate::instance::{self, Repo};
use crate::session::flock;
use crate::store::{self, What};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Drives in one start.
pub const MAX: usize = 4;

const SERIAL_PREFIX: &str = "qengine-";
const SERIAL_DIGITS: usize = 12;

/// How much of the disk and of each partition the fingerprint covers.
const HEAD: u64 = 64 << 10;

/// How long a lock is tried for, as in store.rs: a report that looks at a lock,
/// or a child between its fork and its exec, holds it for an instant.
const RETRY: Duration = Duration::from_millis(300);

// ---- names -----------------------------------------------------------------

/// `qengine-` and the first 12 hex digits of SHA-256 of the canonical path's
/// bytes: 20 characters, all that a virtio disk's serial can hold.
pub fn serial_of(canonical: &Path) -> String {
    let digest = hex(&Sha256::digest(canonical.as_os_str().as_bytes()));
    format!("{SERIAL_PREFIX}{}", &digest[..SERIAL_DIGITS])
}

/// The role and file stem of a layer's overlay for this drive, where the
/// instance's disks have rootfs and data.
pub fn role_of(serial: &str) -> String {
    format!("drive-{}", serial.strip_prefix(SERIAL_PREFIX).unwrap_or(serial))
}

pub fn is_serial(s: &str) -> bool {
    s.strip_prefix(SERIAL_PREFIX)
        .is_some_and(|h| h.len() == SERIAL_DIGITS && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Whether run_qemu.sh can take this path. It splits and globs the word the
/// path is part of, and QEMU splits -drive at commas. The same characters as
/// there, which looks at bytes, so `open` refuses a few more.
pub fn path_ok(p: &str) -> bool {
    p.starts_with('/')
        && !p
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control() || ",*?[\\'\"".contains(c))
}

// ---- fingerprint -----------------------------------------------------------

/// What a drive was when a layer, snapshot or session was put on top of it. The
/// head of every partition is in it since a card's filesystem starts at 1 MiB,
/// where the head of the disk does not show it being formatted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fingerprint {
    pub size: u64,
    pub mtime_ns: i64,
    pub head_sha256: String,
    pub partitions_sha256: Vec<String>,
    /// Fields a later qengine wrote, kept on rewrite.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn mtime_ns(m: &fs::Metadata) -> i64 {
    m.mtime().wrapping_mul(1_000_000_000).wrapping_add(m.mtime_nsec())
}

impl Fingerprint {
    /// What `now` has otherwise, as one mismatch of `drive.SERIAL` whose two
    /// sides hold the fields that differ. Empty when the drive is unchanged.
    pub fn differences(&self, serial: &str, now: &Fingerprint) -> Vec<Mismatch> {
        let (mut a, mut b) = (Map::new(), Map::new());
        let mut differ = |key: &str, x: Value, y: Value| {
            if x != y {
                a.insert(key.into(), x);
                b.insert(key.into(), y);
            }
        };
        differ("size", json!(self.size), json!(now.size));
        differ("mtime_ns", json!(self.mtime_ns), json!(now.mtime_ns));
        differ("head_sha256", json!(self.head_sha256), json!(now.head_sha256));
        differ(
            "partitions_sha256",
            json!(self.partitions_sha256),
            json!(now.partitions_sha256),
        );
        if a.is_empty() {
            return Vec::new();
        }
        vec![Mismatch {
            field: format!("drive.{serial}"),
            snapshot: Value::Object(a),
            current: Value::Object(b),
        }]
    }

    /// Whether a file is as this one was by its size and time alone, for an
    /// image that cannot be opened because it is mounted.
    pub fn size_and_time_of(&self, m: &fs::Metadata) -> bool {
        self.size == m.len() && self.mtime_ns == mtime_ns(m)
    }
}

fn head_sha256(file: &File, at: u64) -> io::Result<String> {
    let mut head = vec![0u8; HEAD as usize];
    let mut n = 0;
    while n < head.len() {
        // An offset past what the kernel takes is past any file's end too.
        let Some(offset) = at.checked_add(n as u64).filter(|o| *o <= i64::MAX as u64) else {
            break;
        };
        match file.read_at(&mut head[n..], offset) {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hex(&Sha256::digest(&head[..n])))
}

// ---- contents --------------------------------------------------------------

/// A partition, or the filesystem on a bare disk. Type, label and UUIDs are
/// spelled as blkid prints them, which is how the guest names them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filesystem {
    /// None for a filesystem on the disk itself.
    pub partition: Option<u32>,
    /// In bytes from the start of the disk.
    pub start: u64,
    /// The partition's size, not the filesystem's. As the table has it, which
    /// in a truncated image reaches past the end.
    pub size_bytes: u64,
    /// None when the partition holds nothing QEngine knows.
    pub filesystem: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub part_uuid: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contents {
    /// gpt, mbr or none.
    pub partition_table: Option<String>,
    pub filesystems: Vec<Filesystem>,
}

/// The sectors MBR entries count in. The guest's virtio disk has 512-byte ones.
const SECTOR: u64 = 512;
/// As many as Linux makes partitions of, whose IDs the guest goes by. An
/// ordinary table has 128.
const MAX_GPT: u32 = 256;
const MAX_LOGICAL: usize = 16;
/// How much of a root directory is searched for its volume label, which is
/// among the first entries. It also ends a cluster chain that loops.
const MAX_DIRECTORY: u64 = 256 << 10;
/// The most one read asks for.
const CHUNK: u64 = 4096;

/// The image being probed. A read past the end is None and so is one that
/// fails, but the failure is kept: probe must not call a disk blank because it
/// could not be read.
struct Source<'a> {
    file: &'a File,
    size: u64,
    failed: RefCell<Option<io::Error>>,
}

impl Source<'_> {
    fn read(&self, at: u64, len: usize) -> Option<Vec<u8>> {
        if at.checked_add(len as u64)? > self.size {
            return None;
        }
        let mut out = vec![0u8; len];
        match self.file.read_exact_at(&mut out, at) {
            Ok(()) => Some(out),
            // The file became shorter since its size was read.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => None,
            Err(e) => {
                self.failed.borrow_mut().get_or_insert(e);
                None
            }
        }
    }

    /// The part of a partition that is in the file.
    fn region(&self, start: u64, len: u64) -> Region<'_> {
        let start = start.min(self.size);
        Region {
            source: self,
            start,
            len: len.min(self.size - start),
        }
    }
}

/// Where one filesystem may be. It cannot be read outside of.
struct Region<'a> {
    source: &'a Source<'a>,
    start: u64,
    len: u64,
}

impl Region<'_> {
    fn read(&self, at: u64, len: usize) -> Option<Vec<u8>> {
        if at.checked_add(len as u64)? > self.len {
            return None;
        }
        self.source.read(self.start + at, len)
    }
}

/// Read what a raw image holds. Only a failure to read the file is an error;
/// damaged or hostile contents are reported as far as they make sense.
pub fn probe(file: &File) -> io::Result<Contents> {
    let source = Source {
        file,
        size: file.metadata()?.len(),
        failed: RefCell::new(None),
    };
    let contents = contents_of(&source);
    match source.failed.into_inner() {
        Some(e) => Err(e),
        None => Ok(contents),
    }
}

fn contents_of(disk: &Source) -> Contents {
    let bare = identify(&disk.region(0, disk.size));
    let (table, parts) = match gpt(disk) {
        Some(parts) => (Some("gpt"), parts),
        // A FAT, exFAT or NTFS boot sector ends in 55AA too, and what an MBR
        // would have as its table is boot code or text there.
        None if bare
            .as_ref()
            .is_some_and(|f| ["vfat", "exfat", "ntfs"].contains(&f.kind)) =>
        {
            (None, Vec::new())
        }
        None => match mbr(disk, bare.is_some()) {
            Some(parts) => (Some("mbr"), parts),
            None => (None, Vec::new()),
        },
    };
    let mut filesystems = Vec::new();
    // Listed beside a table as well: a hybrid ISO has both, and the guest's
    // udev makes links for the whole disk's UUID all the same.
    if let Some(found) = bare {
        filesystems.push(found.into_filesystem(None, 0, disk.size, None));
    }
    for p in parts {
        let found = identify(&disk.region(p.start, p.size)).unwrap_or_default();
        filesystems.push(found.into_filesystem(Some(p.number), p.start, p.size, p.uuid));
    }
    Contents {
        partition_table: table.map(str::to_string),
        filesystems,
    }
}

struct Part {
    number: u32,
    start: u64,
    size: u64,
    uuid: Option<String>,
}

#[derive(Default)]
struct Found {
    kind: &'static str,
    label: Option<String>,
    uuid: Option<String>,
}

impl Found {
    fn into_filesystem(
        self,
        partition: Option<u32>,
        start: u64,
        size_bytes: u64,
        part_uuid: Option<String>,
    ) -> Filesystem {
        Filesystem {
            partition,
            start,
            size_bytes,
            filesystem: (!self.kind.is_empty()).then(|| self.kind.to_string()),
            label: self.label,
            uuid: self.uuid,
            part_uuid,
        }
    }
}

// Every read of a field is checked, so a parser can follow an offset out of the
// image without looking at it first.

fn bytes<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    bytes(b, at).map(u16::from_le_bytes)
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_le_bytes)
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    bytes(b, at).map(u64::from_le_bytes)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    bytes(b, at).map(u16::from_be_bytes)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_be_bytes)
}

fn has(b: &[u8], at: usize, magic: &[u8]) -> bool {
    b.get(at..).is_some_and(|b| b.starts_with(magic))
}

/// Control characters, and the ones that reorder or hide the text around them.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}'
        )
}

/// A label as it can be shown. None when nothing is left.
fn shown(label: &str) -> Option<String> {
    let label: String = label.chars().filter(|c| !hidden(*c)).collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_string())
}

fn text(b: &[u8]) -> Option<String> {
    let end = b.iter().position(|&b| b == 0).unwrap_or(b.len());
    shown(&String::from_utf8_lossy(&b[..end]))
}

fn utf16(b: &[u8], unit: fn([u8; 2]) -> u16) -> Option<String> {
    let units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| unit([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    shown(&String::from_utf16_lossy(&units))
}

/// None for all zeros, which is an ID nobody set and never two disks' in common.
fn uuid(b: Option<[u8; 16]>) -> Option<String> {
    let h = hex(&b.filter(|b| b.iter().any(|&x| x != 0))?);
    Some(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

/// FAT's and exFAT's volume ID.
fn volume_id(id: Option<u32>) -> Option<String> {
    let id = id.filter(|&id| id != 0)?;
    Some(format!("{:04X}-{:04X}", id >> 16, id & 0xffff))
}

// ---- partition tables ------------------------------------------------------

struct DosEntry {
    boot: u8,
    kind: u8,
    start: u64,
    sectors: u64,
}

impl DosEntry {
    fn extended(&self) -> bool {
        matches!(self.kind, 0x05 | 0x0f | 0x85)
    }
}

/// The four entries of an MBR or EBR, of any sector that ends in 55AA.
fn dos_entries(sector: &[u8]) -> Option<Vec<DosEntry>> {
    if !has(sector, 510, &[0x55, 0xaa]) {
        return None;
    }
    sector
        .get(446..510)?
        .chunks_exact(16)
        .map(|e| {
            Some(DosEntry {
                boot: e[0],
                kind: e[4],
                start: le32(e, 8)?.into(),
                sectors: le32(e, 12)?.into(),
            })
        })
        .collect()
}

/// A GPT, which counts only behind a protective MBR, as for the guest's kernel.
/// The CRCs are not checked: a damaged table is still the best answer there is.
fn gpt(disk: &Source) -> Option<Vec<Part>> {
    let first = disk.read(0, SECTOR as usize)?;
    if !dos_entries(&first)?.iter().any(|e| e.kind == 0xee) {
        return None;
    }
    // The backup at the end after the primary, for a disk that lost its start.
    [512u64, 4096]
        .iter()
        .flat_map(|&s| [(s, Some(s)), (s, disk.size.checked_sub(s))])
        .find_map(|(sector, at)| gpt_at(disk, sector, at?))
}

fn gpt_at(disk: &Source, sector: u64, at: u64) -> Option<Vec<Part>> {
    let header = disk.read(at, 92)?;
    if !has(&header, 0, b"EFI PART") {
        return None;
    }
    let entries = le64(&header, 72)?.checked_mul(sector)?;
    let count = le32(&header, 80)?.min(MAX_GPT);
    let width = u64::from(le32(&header, 84)?);
    if !(128..=4096).contains(&width) || entries >= disk.size {
        return None;
    }
    let mut parts = Vec::new();
    for i in 0..count {
        let Some(e) = disk.read(entries.checked_add(u64::from(i) * width)?, 128) else {
            break;
        };
        let (first, last) = (le64(&e, 32)?, le64(&e, 40)?);
        if e[..16].iter().all(|&b| b == 0) || last < first {
            continue;
        }
        let span = |sectors: u64| sectors.checked_mul(sector);
        let (Some(start), Some(size)) = (span(first), (last - first).checked_add(1).and_then(span)) else {
            continue;
        };
        // The first three fields of a GUID are stored little-endian.
        let mut guid = bytes::<16>(&e, 16)?;
        guid[..4].reverse();
        guid[4..6].reverse();
        guid[6..8].reverse();
        parts.push(Part {
            number: i + 1,
            start,
            size,
            uuid: uuid(Some(guid)),
        });
    }
    Some(parts)
}

/// Where partition 1 of a GPT disk lies in the image, as its start and size in
/// bytes. None when there is no such table or partition.
pub(crate) fn first_partition(file: &File) -> io::Result<Option<(u64, u64)>> {
    let source = Source {
        file,
        size: file.metadata()?.len(),
        failed: RefCell::new(None),
    };
    let first = gpt(&source).and_then(|parts| parts.into_iter().find(|p| p.number == 1));
    match source.failed.into_inner() {
        Some(e) => Err(e),
        None => Ok(first.map(|p| (p.start, p.size))),
    }
}

/// An MBR and the logical partitions behind it. An extended partition itself is
/// left out, since it only holds the others. A sector that merely ends in 55AA
/// is one when it has partitions or, on a disk with nothing else, a signature.
fn mbr(disk: &Source, formatted: bool) -> Option<Vec<Part>> {
    let sector = disk.read(0, SECTOR as usize)?;
    let entries = dos_entries(&sector)?;
    let signature = le32(&sector, 440)?;
    let used = entries.iter().any(|e| e.sectors != 0);
    if entries.iter().any(|e| e.boot & 0x7f != 0 || e.kind == 0xee) || !(used || signature != 0 && !formatted) {
        return None;
    }
    let part = |number: u32, start: u64, sectors: u64| Part {
        number,
        start: start * SECTOR,
        size: sectors * SECTOR,
        uuid: (signature != 0).then(|| format!("{signature:08x}-{number:02x}")),
    };
    let mut parts = Vec::new();
    for (n, e) in (1..).zip(&entries) {
        if e.sectors != 0 && !e.extended() {
            parts.push(part(n, e.start, e.sectors));
        }
    }
    let mut number = 5;
    // Where each EBR of the chain was, so that one leading back ends it.
    let mut seen = Vec::new();
    for outer in entries.iter().filter(|e| e.sectors != 0 && e.extended()) {
        let mut at = outer.start;
        while seen.len() < MAX_LOGICAL && !seen.contains(&at) {
            seen.push(at);
            let Some(ebr) = disk.read(at * SECTOR, SECTOR as usize).and_then(|s| dos_entries(&s)) else {
                break;
            };
            // Only the first two mean anything, the rest can be garbage. A
            // partition counts from its EBR, the next EBR from the first one.
            for e in ebr.iter().take(2).filter(|e| e.sectors != 0 && !e.extended()) {
                parts.push(part(number, at + e.start, e.sectors));
                number += 1;
            }
            let Some(next) = ebr.iter().take(2).find(|e| e.sectors != 0 && e.extended()) else {
                break;
            };
            at = outer.start + next.start;
        }
    }
    Some(parts)
}

// ---- filesystems -----------------------------------------------------------

/// The first that fits. In the order of where their signatures lie: what a
/// format leaves of an older filesystem is further in than what it wrote. FAT
/// has no signature worth the name and comes after the others at the start.
fn identify(r: &Region) -> Option<Found> {
    [
        xfs, squashfs, ntfs, exfat, apfs, hfsplus, ext, fat, swap, iso9660, btrfs,
    ]
    .iter()
    .find_map(|parse| parse(r))
}

fn xfs(r: &Region) -> Option<Found> {
    let b = r.read(0, 128)?;
    let block = be32(&b, 4)?;
    if !has(&b, 0, b"XFSB") || !block.is_power_of_two() || !(512..=65536).contains(&block) {
        return None;
    }
    Some(Found {
        kind: "xfs",
        label: text(&b[108..120]),
        uuid: uuid(bytes(&b, 32)),
    })
}

fn squashfs(r: &Region) -> Option<Found> {
    let b = r.read(0, 96)?;
    // No label or UUID in the format.
    (has(&b, 0, b"hsqs") || has(&b, 0, b"sqsh")).then(|| Found {
        kind: "squashfs",
        ..Found::default()
    })
}

fn apfs(r: &Region) -> Option<Found> {
    let b = r.read(0, 64)?;
    has(&b, 32, b"NXSB").then(|| Found {
        kind: "apfs",
        ..Found::default()
    })
}

fn ext(r: &Region) -> Option<Found> {
    let b = r.read(1024, 1024)?;
    // Two bytes are a weak signature, so the block size has to make sense too.
    if !has(&b, 0x38, &[0x53, 0xef]) || le32(&b, 0x18)? > 6 {
        return None;
    }
    let (compat, incompat, ro) = (le32(&b, 0x5c)?, le32(&b, 0x60)?, le32(&b, 0x64)?);
    // has_journal, and what the ext3 driver knows: filetype, recover and
    // meta_bg; sparse_super, large_file and btree_dir. Anything else is ext4's.
    let kind = if incompat & !0x16 != 0 || ro & !0x7 != 0 {
        "ext4"
    } else if compat & 0x4 != 0 {
        "ext3"
    } else {
        "ext2"
    };
    Some(Found {
        kind,
        label: text(&b[0x78..0x88]),
        uuid: uuid(bytes(&b, 0x68)),
    })
}

fn swap(r: &Region) -> Option<Found> {
    // At the end of the first page, whose size is the machine's that made it.
    [4096u64, 8192, 16384, 32768, 65536].iter().find_map(|page| {
        let magic = r.read(page - 10, 10)?;
        if magic != b"SWAPSPACE2" && magic != b"SWAP-SPACE" {
            return None;
        }
        let b = r.read(1024, 44)?;
        Some(Found {
            kind: "swap",
            label: text(&b[28..44]),
            uuid: uuid(bytes(&b, 12)),
        })
    })
}

fn btrfs(r: &Region) -> Option<Found> {
    let b = r.read(64 << 10, 1024)?;
    has(&b, 0x40, b"_BHRfS_M").then(|| Found {
        kind: "btrfs",
        label: text(&b[0x12b..0x22b]),
        uuid: uuid(bytes(&b, 0x20)),
    })
}

fn iso9660(r: &Region) -> Option<Found> {
    let b = r.read(32 << 10, 2048)?;
    if !has(&b, 0, b"\x01CD001") {
        return None;
    }
    // It has no UUID, so its date stands in: modified, or else created.
    let date = |at: usize| {
        let d = std::str::from_utf8(b.get(at..at + 16)?).ok()?;
        if !d.bytes().all(|c| c.is_ascii_digit()) || d.bytes().all(|c| c == b'0') {
            return None;
        }
        let pairs: Vec<&str> = (4..16).step_by(2).map(|i| &d[i..i + 2]).collect();
        Some(format!("{}-{}", &d[..4], pairs.join("-")))
    };
    Some(Found {
        kind: "iso9660",
        label: text(&b[40..72]),
        uuid: date(830).or_else(|| date(813)),
    })
}

enum Look {
    Next,
    End,
    Label(Option<String>),
}

/// Look through the 32-byte entries of a stretch of a FAT or exFAT directory.
fn scan(r: &Region, mut at: u64, len: u64, look: fn(&[u8]) -> Look) -> Look {
    let mut left = len.min(MAX_DIRECTORY);
    while left >= 32 {
        let n = left.min(CHUNK);
        let Some(b) = r.read(at, n as usize) else {
            return Look::End;
        };
        for entry in b.chunks_exact(32) {
            match look(entry) {
                Look::Next => {}
                other => return other,
            }
        }
        at += n;
        left -= n;
    }
    Look::Next
}

/// A directory's clusters, chained through a FAT of 32-bit entries.
struct Chain {
    fat: u64,
    mask: u32,
    /// Where cluster 2, the first there is, begins.
    data: u64,
    /// In bytes.
    cluster: u64,
    clusters: u64,
}

fn scan_chain(r: &Region, chain: &Chain, first: u32, look: fn(&[u8]) -> Look) -> Option<String> {
    let (mut cluster, mut left) = (u64::from(first), MAX_DIRECTORY);
    while left > 0 && (2..chain.clusters.saturating_add(2)).contains(&cluster) {
        let at = chain.data.checked_add((cluster - 2).checked_mul(chain.cluster)?)?;
        let n = chain.cluster.min(left);
        match scan(r, at, n, look) {
            Look::Next => {}
            Look::End => return None,
            Look::Label(label) => return label,
        }
        left -= n;
        cluster = (le32(&r.read(chain.fat.checked_add(cluster * 4)?, 4)?, 0)? & chain.mask).into();
    }
    None
}

fn fat(r: &Region) -> Option<Found> {
    let b = r.read(0, SECTOR as usize)?;
    let sector = u64::from(le16(&b, 11)?);
    let per_cluster = b[13];
    let reserved = u64::from(le16(&b, 14)?);
    let fats = u64::from(b[16]);
    let root_bytes = u64::from(le16(&b, 17)?) * 32;
    if !has(&b, 510, &[0x55, 0xaa])
        || ![512, 1024, 2048, 4096].contains(&sector)
        || !per_cluster.is_power_of_two()
        || reserved == 0
        || fats == 0
        || b[21] < 0xf0
    {
        return None;
    }
    let short = u64::from(le16(&b, 22)?);
    let fat32 = short == 0;
    let fat_sectors = if fat32 { le32(&b, 36)?.into() } else { short };
    let sectors = match le16(&b, 19)? {
        0 => u64::from(le32(&b, 32)?),
        n => n.into(),
    };
    if fat_sectors == 0 || sectors == 0 {
        return None;
    }
    // None of these can overflow: 32 bits times 8 bits times 4096 at most.
    let root = (reserved + fats * fat_sectors) * sector;
    let data = root + root_bytes.next_multiple_of(sector);
    let cluster = u64::from(per_cluster) * sector;
    let label = if fat32 {
        let chain = Chain {
            fat: reserved * sector,
            mask: 0x0fff_ffff,
            data,
            cluster,
            clusters: (sectors * sector).saturating_sub(data) / cluster,
        };
        scan_chain(r, &chain, le32(&b, 44)?, fat_volume_entry)
    } else {
        match scan(r, root, root_bytes, fat_volume_entry) {
            Look::Label(label) => label,
            _ => None,
        }
    };
    // The extended boot record: 0x29, the volume ID, the label. Windows and the
    // devices rename a card in the directory only, so that one goes first.
    let at = if fat32 { 66 } else { 38 };
    let in_boot = || fat_label(b.get(at + 5..at + 16).filter(|_| b[at] == 0x29)?);
    Some(Found {
        kind: "vfat",
        label: label.or_else(in_boot),
        uuid: volume_id(le32(&b, at + 1)),
    })
}

fn fat_label(b: &[u8]) -> Option<String> {
    text(b).filter(|l| l != "NO NAME")
}

fn fat_volume_entry(e: &[u8]) -> Look {
    let attributes = e[11] & 0x3f;
    match e[0] {
        0 => Look::End,
        // Deleted, or a piece of a long name, which has the volume bit as well.
        0xe5 => Look::Next,
        _ if attributes == 0x0f || attributes & 0x18 != 0x08 => Look::Next,
        _ => Look::Label(fat_label(&e[..11])),
    }
}

fn exfat(r: &Region) -> Option<Found> {
    let b = r.read(0, SECTOR as usize)?;
    if !has(&b, 3, b"EXFAT   ") {
        return None;
    }
    let label = || {
        let (sector_shift, cluster_shift) = (u32::from(b[108]), u32::from(b[109]));
        // The format's own limits: 4 KiB sectors and 32 MiB clusters.
        if !(9..=12).contains(&sector_shift) || sector_shift + cluster_shift > 25 {
            return None;
        }
        let chain = Chain {
            fat: u64::from(le32(&b, 80)?) << sector_shift,
            mask: u32::MAX,
            data: u64::from(le32(&b, 88)?) << sector_shift,
            cluster: 1 << (sector_shift + cluster_shift),
            clusters: le32(&b, 92)?.into(),
        };
        scan_chain(r, &chain, le32(&b, 96)?, |e| match e[0] {
            0 => Look::End,
            0x83 => Look::Label(utf16(&e[2..2 + 2 * usize::from(e[1].min(11))], u16::from_le_bytes)),
            _ => Look::Next,
        })
    };
    Some(Found {
        kind: "exfat",
        label: label(),
        uuid: volume_id(le32(&b, 100)),
    })
}

fn ntfs(r: &Region) -> Option<Found> {
    let b = r.read(0, SECTOR as usize)?;
    if !has(&b, 3, b"NTFS    ") {
        return None;
    }
    Some(Found {
        kind: "ntfs",
        label: ntfs_label(r, &b),
        uuid: le64(&b, 72).filter(|&id| id != 0).map(|id| format!("{id:016X}")),
    })
}

/// $VOLUME_NAME in $Volume, the MFT's fourth record.
fn ntfs_label(r: &Region, boot: &[u8]) -> Option<String> {
    let sector = u64::from(le16(boot, 11)?);
    // Both sizes are a count or, as a negative number, a power of two.
    let per_cluster = match boot[13] {
        n @ 1..=128 => u64::from(n),
        n @ 240.. => 1 << (256 - u32::from(n)),
        _ => return None,
    };
    let cluster = sector * per_cluster;
    let record = match boot[64] {
        n @ 1..=127 => u64::from(n) * cluster,
        n @ 240.. => 1 << (256 - u32::from(n)),
        _ => return None,
    };
    if !(512..=65536).contains(&record) || !record.is_power_of_two() {
        return None;
    }
    let at = le64(boot, 48)?.checked_mul(cluster)?.checked_add(3 * record)?;
    let mut b = r.read(at, record as usize)?;
    if !has(&b, 0, b"FILE") {
        return None;
    }
    // The last two bytes of every sector are kept apart, and the name can lie
    // across them.
    let (kept, sectors) = (usize::from(le16(&b, 4)?), usize::from(le16(&b, 6)?));
    for i in 1..sectors {
        let pair = bytes::<2>(&b, kept + 2 * i)?;
        b.get_mut(i * 512 - 2..i * 512)?.copy_from_slice(&pair);
    }
    let mut at = usize::from(le16(&b, 20)?);
    loop {
        let (kind, len) = (le32(&b, at)?, le32(&b, at + 4)? as usize);
        // 24 is the shortest attribute, so this always gets on.
        if kind == u32::MAX || len < 24 {
            return None;
        }
        let attribute = b.get(at..at.checked_add(len)?)?;
        if kind == 0x60 && attribute[8] == 0 {
            let (len, from) = (le32(attribute, 16)? as usize, usize::from(le16(attribute, 20)?));
            return utf16(attribute.get(from..from.checked_add(len)?)?, u16::from_le_bytes);
        }
        at += len;
    }
}

fn hfsplus(r: &Region) -> Option<Found> {
    let b = r.read(1024, 512)?;
    // HFS+ is version 4 and HFSX 5. blkid calls both hfsplus.
    if !(has(&b, 0, b"H+\0\x04") || has(&b, 0, b"HX\0\x05")) {
        return None;
    }
    Some(Found {
        kind: "hfsplus",
        label: hfsplus_label(r, &b),
        // blkid makes one with MD5 from the eight bytes there are.
        uuid: None,
    })
}

/// The volume's name is that of its root folder, the only child of folder 1 and
/// so the first record of the catalog's first leaf.
fn hfsplus_label(r: &Region, header: &[u8]) -> Option<String> {
    let block = u64::from(be32(header, 40)?);
    // From an offset in the catalog file to one on the disk, through the
    // extents in the header. The first leaf is not past those.
    let on_disk = |mut offset: u64| {
        for i in 0..8 {
            let start = u64::from(be32(header, 288 + 8 * i)?) * block;
            let len = u64::from(be32(header, 292 + 8 * i)?) * block;
            if offset < len {
                return start.checked_add(offset);
            }
            offset -= len;
        }
        None
    };
    let tree = r.read(on_disk(0)?, 64)?;
    let (leaf, node) = (be32(&tree, 24)?, be16(&tree, 32)?);
    if node < 512 || !node.is_power_of_two() {
        return None;
    }
    let b = r.read(
        on_disk(u64::from(leaf) * u64::from(node))?,
        usize::from(node).min(CHUNK as usize),
    )?;
    // A leaf with a record in it, whose key has folder 1 as the parent.
    if b[8] != 0xff || be16(&b, 10)? == 0 || be32(&b, 16)? != 1 {
        return None;
    }
    let units = usize::from(be16(&b, 20)?.min(255));
    utf16(b.get(22..22 + 2 * units)?, u16::from_be_bytes)
}

// ---- opening ---------------------------------------------------------------

/// An image opened once, read-only. Everything is asked of this descriptor.
#[derive(Debug)]
pub struct Image {
    /// Canonical.
    pub path: PathBuf,
    pub serial: String,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    /// As it was when opened, which is before the lock.
    pub contents: Contents,
    file: File,
}

fn refuse(code: &str, path: &Path, message: String) -> Error {
    // Lossy, since a path that is not UTF-8 is one of the refusals and has no
    // JSON of its own.
    Error::invalid(code, message).with_details(json!({ "path": path.to_string_lossy() }))
}

/// Open a drive and refuse it unless it is a raw image that is safe to attach.
/// `direct` says the guest will write the file itself rather than an overlay or
/// nothing, so another name for the file and one that is not writable are
/// refused too.
pub fn open(path: &Path, direct: bool) -> Result<Image> {
    let shown = path.display();
    let failed = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => refuse(
            "drive_missing",
            path,
            format!("there is no drive {shown}; check the path, or put the image back there"),
        ),
        // Lossy for the same reason as in refuse.
        _ => Error::io("opening the drive", Path::new(&*path.to_string_lossy()), e),
    };
    let moved = || {
        refuse(
            "drive_link",
            path,
            format!("{shown} was replaced while it was being opened; try again once nothing else changes it"),
        )
    };
    let named = fs::symlink_metadata(path).map_err(failed)?;
    if named.is_symlink() {
        let target = fs::canonicalize(path).map_or("the file it leads to".into(), |t| t.display().to_string());
        return Err(refuse(
            "drive_link",
            path,
            format!("{shown} is a link; give {target} instead"),
        ));
    }
    // Before it is opened, since opening some devices already does something.
    if !named.is_file() {
        return Err(refuse(
            "drive_not_a_file",
            path,
            format!("{shown} is not a regular file; copy a disk or card into a raw image and give that"),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(failed)?;
    // Not what only looks like another path either, in a report or an error.
    let plain = |p: &str| path_ok(p) && !p.chars().any(|c| c.is_whitespace() || hidden(c));
    if !canonical.to_str().is_some_and(plain) {
        return Err(refuse(
            "drive_path",
            path,
            format!(
                "{canonical:?} has a character the launcher cannot pass on; rename or move it so that the whole path \
                 is UTF-8 without spaces, commas, quotes, backslashes, '*', '?' or '['"
            ),
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&canonical)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP | libc::ENXIO) => moved(),
            _ => failed(e),
        })?;
    let held = file.metadata().map_err(failed)?;
    let now = fs::symlink_metadata(path).map_err(failed)?;
    if !held.is_file() || (held.dev(), held.ino()) != (now.dev(), now.ino()) {
        return Err(moved());
    }
    // Before the size: a container's is often odd, and converting it is the
    // answer, not padding it.
    if let Some((name, format)) = container(&file, held.len()).map_err(failed)? {
        return Err(refuse(
            "drive_format",
            path,
            format!(
                "{shown} is a {name} image, and drives are raw; convert it with: \
                 qemu-img convert -f {format} -O raw {} {}",
                shell_quote(&canonical.to_string_lossy()),
                shell_quote(&unused_name(&canonical).to_string_lossy())
            ),
        ));
    }
    if held.len() == 0 {
        return Err(refuse(
            "drive_size",
            path,
            format!("{shown} is empty; give it a size, for example with truncate -s 1G, and format it"),
        ));
    }
    if held.len() % SECTOR != 0 {
        return Err(refuse(
            "drive_size",
            path,
            format!(
                "{shown} is {} bytes, not a whole number of 512-byte sectors; copy it again if it was cut short, or \
                 pad it with truncate -s %512",
                held.len()
            ),
        ));
    }
    if let Some(name) = network_filesystem(&file).map_err(failed)? {
        return Err(refuse(
            "drive_filesystem",
            path,
            format!("{shown} is on {name}, where a lock does not keep other users out; copy it to a local disk"),
        ));
    }
    if direct && held.nlink() > 1 {
        return Err(refuse(
            "drive_link",
            path,
            format!(
                "{shown} has {} names, and the guest's writes would show under all of them; give a copy, or attach \
                 it with --read-only-drive",
                held.nlink()
            ),
        ));
    }
    if direct && !writable(&canonical) {
        return Err(refuse(
            "drive_not_writable",
            path,
            format!("{shown} cannot be written; change its permissions, or attach it with --read-only-drive"),
        ));
    }
    if let Some(device) = loop_device(Path::new("/sys/block"), &canonical, held.dev(), held.ino()) {
        return Err(Error::conflict(
            "drive_mounted",
            format!("{shown} is in use by /dev/{device}; unmount it and run losetup -d /dev/{device}"),
        )
        .with_details(json!({ "path": canonical, "device": format!("/dev/{device}") })));
    }
    let contents = probe(&file).map_err(|e| Error::io("reading the drive", &canonical, e))?;
    Ok(Image {
        serial: serial_of(&canonical),
        path: canonical,
        size: held.len(),
        dev: held.dev(),
        ino: held.ino(),
        contents,
        file,
    })
}

/// The name of a disk image format other than raw, and what qemu-img calls it.
fn container(file: &File, size: u64) -> io::Result<Option<(&'static str, &'static str)>> {
    let read = |at: u64| -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; size.saturating_sub(at).min(SECTOR) as usize];
        match file.read_exact_at(&mut b, at) {
            Ok(()) => Ok(b),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    };
    let head = read(0)?;
    let descriptor = b"# Disk DescriptorFile";
    let known: &[(&[u8], usize, &str, &str)] = &[
        (b"QFI\xfb\0\0\0\x01", 0, "qcow", "qcow"),
        (b"QFI\xfb", 0, "qcow2", "qcow2"),
        (b"KDMV", 0, "VMDK", "vmdk"),
        (b"COWD", 0, "VMDK", "vmdk"),
        (b"vhdxfile", 0, "VHDX", "vhdx"),
        (b"conectix", 0, "VHD", "vpc"),
        (b"\x7f\x10\xda\xbe", 0x40, "VDI", "vdi"),
        (b"QED\0", 0, "QED", "qed"),
        (b"WithoutFreeSpace", 0, "Parallels", "parallels"),
        (b"WithouFreSpacExt", 0, "Parallels", "parallels"),
    ];
    if let Some((_, _, name, format)) = known.iter().find(|(magic, at, ..)| has(&head, *at, magic)) {
        return Ok(Some((name, format)));
    }
    if head
        .get(..descriptor.len())
        .is_some_and(|h| h.eq_ignore_ascii_case(descriptor))
    {
        return Ok(Some(("VMDK", "vmdk")));
    }
    // A fixed VHD is a raw disk with a footer, 511 bytes long from old tools.
    for footer in [512, 511] {
        if size >= footer && has(&read(size - footer)?, 0, b"conectix") {
            return Ok(Some(("VHD", "vpc")));
        }
    }
    Ok(None)
}

/// A name beside the image that nothing has: qemu-img overwrites its output
/// without asking.
fn unused_name(image: &Path) -> PathBuf {
    ["img", "raw", "raw.img"]
        .iter()
        .map(|ext| image.with_extension(ext))
        .chain((1..100).map(|n| image.with_extension(format!("raw{n}.img"))))
        .find(|p| fs::symlink_metadata(p).is_err())
        .unwrap_or_else(|| image.with_extension("converted.img"))
}

/// Asked, not tried: opening the file for writing would tell whoever watches it
/// that it was written.
fn writable(path: &Path) -> bool {
    CString::new(path.as_os_str().as_bytes()).is_ok_and(|p| {
        // SAFETY: p is a C string that outlives the call.
        unsafe { libc::faccessat(libc::AT_FDCWD, p.as_ptr(), libc::W_OK, libc::AT_EACCESS) == 0 }
    })
}

/// The filesystem's name when it is one whose flock is no use: over a network
/// it is a byte-range lock that QEMU's own would run into, or is not sent at
/// all and keeps nobody else out.
#[cfg(target_os = "linux")]
fn network_filesystem(file: &File) -> io::Result<Option<&'static str>> {
    // SAFETY: statfs is plain data, filled by the call for a descriptor that
    // is open.
    let info = unsafe {
        let mut info: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(file.as_raw_fd(), &mut info) != 0 {
            return Err(io::Error::last_os_error());
        }
        info
    };
    // The type's width and sign differ between C libraries, its 32 bits do not.
    Ok(network_name(info.f_type as u32))
}

#[cfg(not(target_os = "linux"))]
fn network_filesystem(_: &File) -> io::Result<Option<&'static str>> {
    Ok(None)
}

/// From linux/magic.h, and OpenAFS's own.
#[cfg(target_os = "linux")]
fn network_name(magic: u32) -> Option<&'static str> {
    Some(match magic {
        0x6969 => "NFS",
        0x517b | 0xff53_4d42 | 0xfe53_4d42 => "SMB",
        0x0102_1997 => "9p",
        0x5346_414f | 0x6b41_4653 => "AFS",
        0x00c3_6400 => "Ceph",
        _ => return None,
    })
}

/// The loop device a file is attached to, among those /sys shows. One attached
/// in a container by a path that means nothing here is not found.
fn loop_device(sys_block: &Path, path: &Path, dev: u64, ino: u64) -> Option<String> {
    for entry in fs::read_dir(sys_block).into_iter().flatten().flatten() {
        // Only a loop device that is attached has the file.
        let Ok(backing) = fs::read(entry.path().join("loop/backing_file")) else {
            continue;
        };
        let backing = backing.strip_suffix(b"\n").unwrap_or(&backing);
        let backing = backing.strip_suffix(b" (deleted)").unwrap_or(backing);
        let backing = Path::new(std::ffi::OsStr::from_bytes(backing));
        if backing == path || fs::metadata(backing).is_ok_and(|m| (m.dev(), m.ino()) == (dev, ino)) {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

impl Image {
    /// flock the image itself. It lasts as long as any copy of the descriptor,
    /// so QEMU inheriting it keeps the file locked for as long as it can write.
    pub fn lock(&self, exclusive: bool) -> Result<()> {
        let mode = libc::LOCK_NB | if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
        let until = Instant::now() + RETRY;
        loop {
            match flock(&self.file, mode) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    if Instant::now() >= until {
                        return Err(Error::conflict(
                            "drive_busy",
                            format!(
                                "{} is in use by another session or program; stop that first, or give a copy",
                                self.path.display()
                            ),
                        )
                        .with_details(json!({ "path": self.path })));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(Error::io("locking the drive", &self.path, e)),
            }
        }
    }

    /// Whether the path still leads to this file, itself and not by a link put
    /// in its place.
    pub fn is_current(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == (self.dev, self.ino))
    }

    /// The drive as it is now, `contents` with it: another session can have
    /// changed the image before this one had the lock.
    pub fn fingerprint(&mut self) -> Result<Fingerprint> {
        let mut read = || -> io::Result<Fingerprint> {
            // First, so that a write during the rest shows as a later one.
            let m = self.file.metadata()?;
            self.size = m.len();
            self.contents = probe(&self.file)?;
            let partitions = self.contents.filesystems.iter().filter(|f| f.partition.is_some());
            Ok(Fingerprint {
                size: m.len(),
                // Wraps for a date after 2262, which any file can be given.
                mtime_ns: mtime_ns(&m),
                head_sha256: head_sha256(&self.file, 0)?,
                partitions_sha256: partitions
                    .map(|f| head_sha256(&self.file, f.start))
                    .collect::<io::Result<_>>()?,
                extra: BTreeMap::new(),
            })
        };
        read().map_err(|e| Error::io("reading the drive", &self.path, e))
    }

    /// Refuse again what `open` did and somebody may have changed before the
    /// lock: the size, and whether the file has another name.
    pub fn recheck(&self, writes: bool) -> Result<()> {
        let links = self
            .file
            .metadata()
            .map_err(|e| Error::io("reading the drive", &self.path, e))?
            .nlink();
        if self.size == 0 || self.size % SECTOR != 0 || writes && links != 1 {
            return Err(Error::conflict(
                "drive_changed",
                format!(
                    "{} was changed while it was being opened; try again",
                    self.path.display()
                ),
            )
            .with_details(json!({ "path": self.path })));
        }
        Ok(())
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn into_raw_fd(self) -> RawFd {
        self.file.into_raw_fd()
    }
}

// ---- against the instances and each other ----------------------------------

/// Refuse a file that is QEngine's own: anything under the instances, layers,
/// snapshots or sessions, and any instance's disk by whatever name.
pub fn refuse_instance_disk(repo: &Repo, state_root: &Path, image: &Image) -> Result<()> {
    let refused = |what: String| {
        refuse(
            "drive_is_instance_disk",
            &image.path,
            format!(
                "{} {what}; a drive has to be a file of your own, so give a copy kept elsewhere",
                image.path.display()
            ),
        )
    };
    let instances = repo.instances_dir();
    let roots = [
        (instances.clone(), "the instances"),
        (store::root(repo, What::Layer), "the layers"),
        (store::root(repo, What::Snapshot), "the snapshots"),
        (state_root.to_path_buf(), "the sessions"),
        // A push goes on with the parts it finds and renames them into place.
        (crate::remote::push::incoming_root(repo), "what is being pushed"),
    ];
    for (root, what) in roots {
        // The image's path is canonical, and build/ is often a link.
        let real = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if image.path.starts_with(&real) || image.path.starts_with(&root) {
            return Err(refused(format!("is among {what} in {}", root.display())));
        }
    }
    let same = |p: &Path| fs::metadata(p).is_ok_and(|m| (m.dev(), m.ino()) == (image.dev, image.ino));
    // What run_qemu.sh takes when it is run by hand with no image named.
    for name in ["rootfs_out.img", "data_disk.img", "emmc.img"] {
        if same(&repo.root.join("build").join(name)) {
            return Err(refused(format!("is the launcher's own build/{name}")));
        }
    }
    let entries = match fs::read_dir(&instances) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("reading", &instances, e)),
    };
    for entry in entries {
        let dir = entry.map_err(|e| Error::io("reading", &instances, e))?.path();
        // Whatever images lie in the directory, too. An instance.env that does
        // not parse names none, and a build that did not finish has none.
        let mut disks: Vec<PathBuf> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|f| f.path())
            .filter(|p| p.extension().is_some_and(|x| x == "img"))
            .collect();
        if let Ok(env) = instance::read_env(&dir.join("instance.env")) {
            for key in ["ROOTFS_IMG", "DATA_IMG", "SD_IMG"] {
                // A relative one is taken from where the launcher is run, which
                // for a session is where qengine is.
                if let Some(value) = env.get(key).filter(|v| !v.is_empty()) {
                    disks.push(PathBuf::from(value));
                    disks.push(repo.root.join(value));
                }
            }
        }
        if let Some(disk) = disks.iter().find(|p| same(p)) {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            return Err(refused(format!(
                "is a disk of the instance {name}, the same file as {}",
                disk.display()
            )));
        }
    }
    Ok(())
}

/// Refuse two disks that share a filesystem UUID or a partition GUID. The guest
/// finds its own disks by those: it could mount the wrong one, or run its mkfs
/// and resize units on it.
pub fn refuse_shared_ids(all: &[(String, Contents)]) -> Result<()> {
    let mut seen: BTreeMap<(&str, String), usize> = BTreeMap::new();
    for (i, (name, contents)) in all.iter().enumerate() {
        for f in &contents.filesystems {
            for (what, id) in [("filesystem UUID", &f.uuid), ("partition GUID", &f.part_uuid)] {
                let Some(id) = id else { continue };
                // Two on the same disk are what that disk is like, attached
                // here or anywhere.
                let first = *seen.entry((what, id.to_ascii_lowercase())).or_insert(i);
                if first != i {
                    let other = &all[first].0;
                    return Err(Error::invalid(
                        "drive_id_conflict",
                        format!(
                            "{name} and {other} have the same {what}, {id}, so the guest could take one for the \
                             other; attach only one, or give the drive a new ID"
                        ),
                    )
                    .with_details(json!({ "between": [other, name], "kind": what, "id": id })));
                }
            }
        }
    }
    Ok(())
}

// ---- what QEMU has open ----------------------------------------------------

/// What the supervisor expects of a running QEMU.
#[derive(Debug, Clone)]
pub struct Expected {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub writable: bool,
    /// The locked descriptor QEMU was started with, by its number there. It
    /// proves nothing about what QEMU opened.
    pub inherited: RawFd,
}

/// Check that QEMU opened the files that were checked and locked, and no others
/// by their paths, for writing exactly where that is meant. The error is a
/// sentence saying what was found.
#[cfg(target_os = "linux")]
pub fn confirm_open(pid: i32, expected: &[Expected]) -> std::result::Result<(), String> {
    let dir = PathBuf::from(format!("/proc/{pid}/fd"));
    let unreadable = |e: io::Error| format!("the files QEMU (PID {pid}) has open cannot be read: {e}");
    let mut open = Vec::new();
    for entry in fs::read_dir(&dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<RawFd>().ok()) else {
            continue;
        };
        // One that is gone by now was closed, and is not open.
        let Ok(link) = fs::read_link(entry.path()) else {
            continue;
        };
        let file = fs::metadata(entry.path()).ok().map(|m| (m.dev(), m.ino()));
        let flags = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))
            .ok()
            .and_then(|info| {
                let flags = info.lines().find_map(|l| l.strip_prefix("flags:"))?;
                i32::from_str_radix(flags.trim(), 8).ok()
            });
        // Closed meanwhile, or else unknown, which must not pass for harmless.
        if (file.is_none() || flags.is_none()) && fs::symlink_metadata(entry.path()).is_err() {
            continue;
        }
        open.push((fd, link, file, flags));
    }
    for e in expected {
        let path = e.path.display();
        let (mut readers, mut writers) = (0, 0);
        for (fd, link, file, flags) in open.iter().filter(|(fd, ..)| *fd != e.inherited) {
            if *file != Some((e.dev, e.ino)) {
                let link = link.as_os_str().as_bytes();
                let link = link.strip_suffix(b" (deleted)").unwrap_or(link);
                if link == e.path.as_os_str().as_bytes() {
                    if file.is_none() {
                        return Err(format!("what QEMU opened at {path} cannot be read (descriptor {fd})"));
                    }
                    return Err(format!(
                        "QEMU opened another file at {path} than the one that was checked (descriptor {fd})"
                    ));
                }
                continue;
            }
            match flags {
                None => return Err(format!("how QEMU opened {path} cannot be read (descriptor {fd})")),
                // A mere name for the file, neither read nor written through.
                Some(f) if f & libc::O_PATH != 0 => {}
                Some(f) if f & libc::O_ACCMODE == libc::O_RDONLY => readers += 1,
                Some(_) if !e.writable => {
                    return Err(format!(
                        "QEMU opened {path} for writing, which this session must not write (descriptor {fd})"
                    ));
                }
                Some(_) => writers += 1,
            }
        }
        if e.writable && writers == 0 && readers > 0 {
            return Err(format!(
                "QEMU opened {path} only for reading, and the guest is to write it"
            ));
        }
        if readers + writers == 0 {
            return Err(format!("QEMU has not opened {path}"));
        }
    }
    Ok(())
}

/// Without /proc only the path can be compared again.
#[cfg(not(target_os = "linux"))]
pub fn confirm_open(_pid: i32, expected: &[Expected]) -> std::result::Result<(), String> {
    for e in expected {
        if !fs::symlink_metadata(&e.path).is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == (e.dev, e.ino)) {
            return Err(format!("{} is no longer the file that was checked", e.path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat_record::testing::Checkout;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::{Child, Command, Stdio};

    const UUID: [u8; 16] = [
        0x7c, 0x54, 0xc0, 0x72, 0x43, 0xbb, 0x46, 0x69, 0xb5, 0x1d, 0x01, 0xdf, 0x18, 0x7c, 0xe5, 0x40,
    ];
    const UUID_TEXT: &str = "7c54c072-43bb-4669-b51d-01df187ce540";

    /// A directory of the test's own, removed when dropped. Canonical, since
    /// macOS's temporary directory is behind a link.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let dir = std::env::temp_dir().join(format!("qengine-drive-{}", crate::session::new_id().unwrap()));
            fs::create_dir(&dir).unwrap();
            Dir(dir.canonicalize().unwrap())
        }

        fn write(&self, name: &str, body: &[u8]) -> PathBuf {
            let p = self.0.join(name);
            fs::write(&p, body).unwrap();
            p
        }

        fn sparse(&self, name: &str, size: u64) -> PathBuf {
            let p = self.0.join(name);
            File::create(&p).unwrap().set_len(size).unwrap();
            p
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn put(b: &mut [u8], at: usize, what: &[u8]) {
        b[at..at + what.len()].copy_from_slice(what);
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn probe_path(p: &Path) -> Contents {
        probe(&File::open(p).unwrap()).unwrap()
    }

    fn probe_bytes(b: &[u8]) -> Contents {
        let dir = Dir::new();
        probe_path(&dir.write("image", b))
    }

    /// The one filesystem on a bare disk, as (type, label, uuid).
    fn bare(b: &[u8]) -> (String, Option<String>, Option<String>) {
        let c = probe_bytes(b);
        assert_eq!(c.partition_table, None);
        assert_eq!(c.filesystems.len(), 1, "{c:?}");
        let f = c.filesystems[0].clone();
        assert_eq!(
            (f.partition, f.start, f.size_bytes, f.part_uuid),
            (None, 0, b.len() as u64, None)
        );
        (f.filesystem.unwrap(), f.label, f.uuid)
    }

    fn is(kind: &str, label: Option<&str>, uuid: Option<&str>) -> (String, Option<String>, Option<String>) {
        (kind.into(), label.map(str::to_string), uuid.map(str::to_string))
    }

    // ---- hand-made images ----

    fn ext_image(compat: u32, incompat: u32, ro: u32) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        put(&mut b, 1024 + 0x38, &[0x53, 0xef]);
        put(&mut b, 1024 + 0x5c, &compat.to_le_bytes());
        put(&mut b, 1024 + 0x60, &incompat.to_le_bytes());
        put(&mut b, 1024 + 0x64, &ro.to_le_bytes());
        put(&mut b, 1024 + 0x68, &UUID);
        put(&mut b, 1024 + 0x78, b"card\n\x1b[1m");
        b
    }

    /// FAT32 with clusters of one sector whose root directory is two, the
    /// volume's entry in the second.
    fn fat32_image(in_root: Option<&[u8; 11]>, in_boot: &[u8; 11]) -> Vec<u8> {
        let mut b = vec![0u8; 64 * 512];
        put(&mut b, 0, &[0xeb, 0x58, 0x90]);
        put(&mut b, 11, &512u16.to_le_bytes());
        b[13] = 1;
        put(&mut b, 14, &2u16.to_le_bytes());
        b[16] = 2;
        b[21] = 0xf8;
        put(&mut b, 32, &64u32.to_le_bytes());
        put(&mut b, 36, &1u32.to_le_bytes());
        put(&mut b, 44, &2u32.to_le_bytes());
        b[66] = 0x29;
        put(&mut b, 67, &0x1234_abcdu32.to_le_bytes());
        put(&mut b, 71, in_boot);
        put(&mut b, 510, &[0x55, 0xaa]);
        // Cluster 2 leads to 5, and 5 ends. The top four bits mean nothing.
        put(&mut b, 1024 + 8, &0xf000_0005u32.to_le_bytes());
        put(&mut b, 1024 + 20, &0x0fff_ffffu32.to_le_bytes());
        let data = 4 * 512;
        for i in 0..16 {
            let mut e = [b'X'; 32];
            // By turns a file, a deleted label and a piece of a long name.
            (e[0], e[11]) = [(b'X', 0x20), (0xe5, 0x08), (0x41, 0x0f)][i % 3];
            put(&mut b, data + 32 * i, &e);
        }
        if let Some(label) = in_root {
            put(&mut b, data + 3 * 512, label);
            b[data + 3 * 512 + 11] = 0x08;
        }
        b
    }

    fn fat16_image() -> Vec<u8> {
        let mut b = vec![0u8; 64 * 512];
        put(&mut b, 11, &512u16.to_le_bytes());
        b[13] = 1;
        put(&mut b, 14, &1u16.to_le_bytes());
        b[16] = 1;
        put(&mut b, 17, &32u16.to_le_bytes());
        put(&mut b, 19, &64u16.to_le_bytes());
        b[21] = 0xf8;
        put(&mut b, 22, &1u16.to_le_bytes());
        b[38] = 0x29;
        put(&mut b, 39, &0x0000_00ffu32.to_le_bytes());
        put(&mut b, 43, b"BOOT LABEL ");
        put(&mut b, 510, &[0x55, 0xaa]);
        put(&mut b, 1024, b"ROOT LABEL ");
        b[1024 + 11] = 0x28;
        b
    }

    fn exfat_image() -> Vec<u8> {
        let mut b = vec![0u8; 64 * 512];
        put(&mut b, 3, b"EXFAT   ");
        put(&mut b, 80, &2u32.to_le_bytes());
        put(&mut b, 88, &4u32.to_le_bytes());
        put(&mut b, 92, &32u32.to_le_bytes());
        put(&mut b, 96, &3u32.to_le_bytes());
        put(&mut b, 100, &0x1234_abcdu32.to_le_bytes());
        b[108] = 9;
        put(&mut b, 510, &[0x55, 0xaa]);
        // The root is cluster 3 and then 9, full of files up to the label.
        put(&mut b, 1024 + 12, &9u32.to_le_bytes());
        put(&mut b, 1024 + 36, &u32::MAX.to_le_bytes());
        for i in 0..16 {
            b[(4 + 1) * 512 + 32 * i] = 0x85;
        }
        let e = (4 + 7) * 512;
        b[e] = 0x83;
        b[e + 1] = 8;
        put(&mut b, e + 2, &utf16le("Müs\u{202e}ic\u{7}!"));
        b
    }

    fn ntfs_image() -> Vec<u8> {
        let mut b = vec![0u8; 64 * 512];
        put(&mut b, 3, b"NTFS    ");
        put(&mut b, 11, &512u16.to_le_bytes());
        b[13] = 2;
        put(&mut b, 48, &4u64.to_le_bytes());
        // 1024 bytes a record, as 2 to the 10th.
        b[64] = 0xf6;
        put(&mut b, 72, &0x00c4_1277_7a8a_edbeu64.to_le_bytes());
        put(&mut b, 510, &[0x55, 0xaa]);
        let r = 4 * 1024 + 3 * 1024;
        put(&mut b, r, b"FILE");
        put(&mut b, r + 4, &48u16.to_le_bytes());
        put(&mut b, r + 6, &3u16.to_le_bytes());
        put(&mut b, r + 20, &56u16.to_le_bytes());
        // An attribute to step over, then the name, across a sector's end.
        put(&mut b, r + 56, &0x10u32.to_le_bytes());
        put(&mut b, r + 60, &(424u32).to_le_bytes());
        let a = r + 480;
        put(&mut b, a, &0x60u32.to_le_bytes());
        put(&mut b, a + 4, &48u32.to_le_bytes());
        put(&mut b, a + 16, &14u32.to_le_bytes());
        put(&mut b, a + 20, &24u16.to_le_bytes());
        put(&mut b, a + 24, &utf16le("Samples"));
        // What was in the last two bytes of the first sector is kept apart.
        let end = r + 510;
        b.copy_within(end..end + 2, r + 50);
        put(&mut b, end, &[1, 0]);
        put(&mut b, r + 1022, &[1, 0]);
        b
    }

    fn hfs_image(magic: &[u8; 4]) -> Vec<u8> {
        let mut b = vec![0u8; 64 * 512];
        put(&mut b, 1024, magic);
        put(&mut b, 1024 + 40, &512u32.to_be_bytes());
        put(&mut b, 1024 + 104, &[0x32, 0x49, 0x3f, 0x87, 0xb2, 0xd7, 0xea, 0x0f]);
        // The catalog in two extents, its first leaf in the second.
        for (i, n) in [8u32, 1, 20, 4].iter().enumerate() {
            put(&mut b, 1024 + 288 + 4 * i, &n.to_be_bytes());
        }
        put(&mut b, 8 * 512 + 24, &2u32.to_be_bytes());
        put(&mut b, 8 * 512 + 32, &512u16.to_be_bytes());
        let leaf = 21 * 512;
        b[leaf + 8] = 0xff;
        put(&mut b, leaf + 10, &1u16.to_be_bytes());
        put(&mut b, leaf + 16, &1u32.to_be_bytes());
        put(&mut b, leaf + 20, &4u16.to_be_bytes());
        put(&mut b, leaf + 22, &[0, b'M', 0, b'a', 0, b'c', 0, b'!']);
        b
    }

    fn iso_image() -> Vec<u8> {
        let mut b = vec![0u8; 34 << 10];
        put(&mut b, 32 << 10, b"\x01CD001");
        put(&mut b, (32 << 10) + 40, b"DISC ONE                        ");
        put(&mut b, (32 << 10) + 813, b"2024010203040506");
        put(&mut b, (32 << 10) + 830, b"0000000000000000");
        b
    }

    fn btrfs_image() -> Vec<u8> {
        let mut b = vec![0u8; 68 << 10];
        put(&mut b, (64 << 10) + 0x20, &UUID);
        put(&mut b, (64 << 10) + 0x40, b"_BHRfS_M");
        put(&mut b, (64 << 10) + 0x12b, b"b label");
        b
    }

    fn swap_image(page: usize) -> Vec<u8> {
        let mut b = vec![0u8; 2 * page];
        put(&mut b, 1024 + 12, &UUID);
        put(&mut b, 1024 + 28, b"swp");
        put(&mut b, page - 10, b"SWAPSPACE2");
        b
    }

    fn xfs_image() -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        put(&mut b, 0, b"XFSB");
        put(&mut b, 4, &4096u32.to_be_bytes());
        put(&mut b, 32, &UUID);
        put(&mut b, 108, b"twelve bytes");
        b
    }

    fn dos_entry(b: &mut [u8], sector: usize, n: usize, kind: u8, start: u32, sectors: u32) {
        let at = sector * 512 + 446 + 16 * n;
        b[at + 4] = kind;
        put(b, at + 8, &start.to_le_bytes());
        put(b, at + 12, &sectors.to_le_bytes());
        put(b, sector * 512 + 510, &[0x55, 0xaa]);
    }

    /// Two primaries, an extended partition and two logical ones in it.
    fn mbr_image() -> Vec<u8> {
        let mut b = vec![0u8; 256 * 512];
        put(&mut b, 440, &0xdead_beefu32.to_le_bytes());
        dos_entry(&mut b, 0, 0, 0x83, 8, 8);
        dos_entry(&mut b, 0, 1, 0x05, 64, 128);
        dos_entry(&mut b, 0, 3, 0x0c, 16, 32);
        dos_entry(&mut b, 64, 0, 0x83, 4, 8);
        dos_entry(&mut b, 64, 1, 0x05, 32, 32);
        dos_entry(&mut b, 96, 0, 0x83, 4, 8);
        put(&mut b, 8 * 512, &ext_image(4, 0x42, 0));
        put(&mut b, 100 * 512, &ext_image(0, 2, 0));
        b
    }

    /// A GPT of 128 entries with partitions 1 and 3, and its backup.
    fn gpt_image(sector: usize) -> Vec<u8> {
        let mut b = vec![0u8; 128 * sector];
        dos_entry(&mut b, 0, 0, 0xee, 1, u32::MAX);
        let last = b.len() - sector;
        let table = 128 * 128;
        let (first, second) = (2 * sector, last - table);
        for (header, entries) in [(sector, first), (last, second)] {
            put(&mut b, header, b"EFI PART");
            put(&mut b, header + 72, &((entries / sector) as u64).to_le_bytes());
            put(&mut b, header + 80, &128u32.to_le_bytes());
            put(&mut b, header + 84, &128u32.to_le_bytes());
            for (n, start, end) in [(0, 40u64, 47u64), (2, 48, 63)] {
                let e = entries + n * 128;
                put(&mut b, e, &[0xaf; 16]);
                put(&mut b, e + 16, &UUID);
                b[e + 31] = n as u8;
                put(&mut b, e + 32, &start.to_le_bytes());
                put(&mut b, e + 40, &end.to_le_bytes());
            }
        }
        put(&mut b, 40 * sector, &xfs_image());
        b
    }

    fn images() -> Vec<Vec<u8>> {
        vec![
            ext_image(4, 0x42, 0),
            fat32_image(Some(b"MUSIC CARD "), b"NO NAME    "),
            fat16_image(),
            exfat_image(),
            ntfs_image(),
            hfs_image(b"H+\0\x04"),
            iso_image(),
            btrfs_image(),
            swap_image(4096),
            xfs_image(),
            mbr_image(),
            gpt_image(512),
            gpt_image(4096),
        ]
    }

    // ---- names ----

    #[test]
    fn serials_come_from_the_path_alone() {
        // printf %s /home/me/usb.img | sha256sum
        let digest = hex(&Sha256::digest(b"/home/me/usb.img"));
        let s = serial_of(Path::new("/home/me/usb.img"));
        assert_eq!(s, format!("qengine-{}", &digest[..12]));
        assert_eq!(s.len(), 20);
        assert!(is_serial(&s));
        assert_ne!(s, serial_of(Path::new("/home/me/usb2.img")));
        assert_eq!(role_of("qengine-0123456789ab"), "drive-0123456789ab");
        for bad in [
            "",
            "qengine-",
            "qengine-0123456789a",
            "qengine-0123456789abc",
            "qengine-0123456789AB",
            "qengine-0123456789ag",
            "Qengine-0123456789ab",
            "qengine-0123456789ab\n",
            "qengine-0123456789é",
        ] {
            assert!(!is_serial(bad), "{bad:?}");
        }
    }

    #[test]
    fn paths_the_launcher_can_split_and_glob() {
        for good in ["/a", "/home/me/usb.img", "/ü/a$b;(c)&d", "/a:b=c]"] {
            assert!(path_ok(good), "{good}");
        }
        for bad in [
            "",
            "a",
            "./a",
            "/a b",
            "/a\tb",
            "/a\nb",
            "/a,b",
            "/a*",
            "/a?",
            "/a[b",
            "/a\\b",
            "/a'b",
            "/a\"b",
            "/a\0b",
            "/a\u{7f}b",
        ] {
            assert!(!path_ok(bad), "{bad:?}");
        }
        // The launcher sees bytes and would take these; a drive is not called so.
        let dir = Dir::new();
        for odd in ["a\u{a0}b", "a\u{9b}b", "a\u{202e}b", "a\u{200b}b", "a\u{e0041}"] {
            assert_eq!(code(open(&dir.sparse(odd, 512), false)), "drive_path", "{odd:?}");
        }
    }

    // ---- contents ----

    #[test]
    fn hand_made_filesystems() {
        let ext = |kind| is(kind, Some("card[1m"), Some(UUID_TEXT));
        assert_eq!(bare(&ext_image(0, 0x2, 0x1)), ext("ext2"));
        assert_eq!(bare(&ext_image(0x4, 0x6, 0x3)), ext("ext3"));
        assert_eq!(bare(&ext_image(0x4, 0x42, 0x3)), ext("ext4"));
        assert_eq!(bare(&ext_image(0x4, 0x2, 0x8)), ext("ext4"));
        // What instance disks look like in other modules' tests.
        assert_eq!(
            bare(&crate::ext4::fake_superblock(UUID_TEXT)),
            is("ext2", None, Some(UUID_TEXT))
        );
        let fat = |label| is("vfat", label, Some("1234-ABCD"));
        assert_eq!(
            bare(&fat32_image(Some(b"MUSIC CARD "), b"OLD NAME   ")),
            fat(Some("MUSIC CARD"))
        );
        assert_eq!(bare(&fat32_image(None, b"OLD NAME   ")), fat(Some("OLD NAME")));
        assert_eq!(bare(&fat32_image(None, b"NO NAME    ")), fat(None));
        assert_eq!(bare(&fat16_image()), is("vfat", Some("ROOT LABEL"), Some("0000-00FF")));
        assert_eq!(bare(&exfat_image()), is("exfat", Some("Müsic!"), Some("1234-ABCD")));
        assert_eq!(
            bare(&ntfs_image()),
            is("ntfs", Some("Samples"), Some("00C412777A8AEDBE"))
        );
        let hfs = is("hfsplus", Some("Mac!"), None);
        assert_eq!(bare(&hfs_image(b"H+\0\x04")), hfs);
        assert_eq!(bare(&hfs_image(b"HX\0\x05")), hfs);
        assert_eq!(
            bare(&iso_image()),
            is("iso9660", Some("DISC ONE"), Some("2024-01-02-03-04-05-06"))
        );
        assert_eq!(bare(&btrfs_image()), is("btrfs", Some("b label"), Some(UUID_TEXT)));
        for page in [4096, 65536] {
            assert_eq!(bare(&swap_image(page)), is("swap", Some("swp"), Some(UUID_TEXT)));
        }
        assert_eq!(bare(&xfs_image()), is("xfs", Some("twelve bytes"), Some(UUID_TEXT)));
        let mut b = vec![0u8; 4096];
        put(&mut b, 32, b"NXSB");
        assert_eq!(bare(&b), is("apfs", None, None));
        let mut b = vec![0u8; 4096];
        put(&mut b, 0, b"hsqs");
        assert_eq!(bare(&b), is("squashfs", None, None));
    }

    #[test]
    fn an_id_of_zeros_is_none() {
        let mut b = fat16_image();
        put(&mut b, 39, &[0; 4]);
        assert_eq!(bare(&b).2, None);
        let mut b = xfs_image();
        put(&mut b, 32, &[0; 16]);
        assert_eq!(bare(&b).2, None);
    }

    #[test]
    fn a_disk_with_nothing_on_it() {
        assert_eq!(probe_bytes(&[]), Contents::default());
        assert_eq!(probe_bytes(&[0; 512]), Contents::default());
        assert_eq!(probe_bytes(&[0; 1 << 20]), Contents::default());
        // A signature and no partition: only a table when it has an ID.
        let mut b = vec![0u8; 4096];
        put(&mut b, 510, &[0x55, 0xaa]);
        assert_eq!(probe_bytes(&b), Contents::default());
        b[440] = 1;
        assert_eq!(probe_bytes(&b).partition_table.as_deref(), Some("mbr"));
    }

    #[test]
    fn a_boot_sector_is_not_a_partition_table() {
        // Each with bytes that would read as a partition.
        for mut b in [
            fat16_image(),
            fat32_image(None, b"NO NAME    "),
            exfat_image(),
            ntfs_image(),
        ] {
            dos_entry(&mut b, 0, 0, 0x83, 1, 8);
            let c = probe_bytes(&b);
            assert_eq!((c.partition_table, c.filesystems.len()), (None, 1));
        }
        // ext4 leaves the first sector to a boot loader.
        let mut b = ext_image(4, 0x42, 0);
        put(&mut b, 440, &[1, 2, 3, 4]);
        put(&mut b, 510, &[0x55, 0xaa]);
        assert_eq!(bare(&b).0, "ext4");
        b[446] = 0x33;
        dos_entry(&mut b, 0, 0, 0x83, 1, 8);
        assert_eq!(bare(&b).0, "ext4");
    }

    #[test]
    fn mbr_with_logical_partitions() {
        let c = probe_bytes(&mbr_image());
        assert_eq!(c.partition_table.as_deref(), Some("mbr"));
        let got: Vec<_> = c
            .filesystems
            .iter()
            .map(|f| {
                (
                    f.partition.unwrap(),
                    f.start / 512,
                    f.size_bytes / 512,
                    f.filesystem.as_deref(),
                    f.part_uuid.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (1, 8, 8, Some("ext4"), "deadbeef-01"),
                (4, 16, 32, None, "deadbeef-04"),
                (5, 68, 8, None, "deadbeef-05"),
                (6, 100, 8, Some("ext2"), "deadbeef-06"),
            ]
        );
    }

    #[test]
    fn a_chain_of_logical_partitions_ends() {
        // Back to itself, back to the one before, and on without end.
        for (sector, next) in [(96, 32), (96, 0)] {
            let mut b = mbr_image();
            dos_entry(&mut b, sector, 1, 0x05, next, 32);
            assert_eq!(probe_bytes(&b).filesystems.len(), 4, "{next}");
        }
        let mut b = vec![0u8; 256 * 512];
        dos_entry(&mut b, 0, 0, 0x05, 1, 200);
        for i in 0..100 {
            dos_entry(&mut b, 1 + i, 0, 0x83, 1, 1);
            dos_entry(&mut b, 1 + i, 1, 0x05, 1 + i as u32, 1);
        }
        let c = probe_bytes(&b);
        assert_eq!(c.filesystems.len(), MAX_LOGICAL);
        assert_eq!(c.filesystems[0].part_uuid, None, "the disk has no signature");
    }

    #[test]
    fn gpt_with_both_sector_sizes_and_from_its_backup() {
        for sector in [512, 4096] {
            let mut image = gpt_image(sector);
            let c = probe_bytes(&image);
            assert_eq!(c.partition_table.as_deref(), Some("gpt"));
            let f = &c.filesystems;
            assert_eq!(f.len(), 2);
            assert_eq!((f[0].partition, f[1].partition), (Some(1), Some(3)));
            assert_eq!((f[0].start, f[0].size_bytes), (40 * sector as u64, 8 * sector as u64));
            assert_eq!(f[0].filesystem.as_deref(), Some("xfs"));
            assert_eq!(f[1].filesystem, None);
            // The first three fields the other way round, all lower case.
            assert_eq!(f[0].part_uuid.as_deref(), Some("72c0547c-bb43-6946-b51d-01df187ce500"));
            image[sector..2 * sector].fill(0);
            assert_eq!(probe_bytes(&image), c, "the backup");
            // The kernel does not look for one without a protective MBR.
            image[450] = 0;
            assert_ne!(probe_bytes(&image).partition_table.as_deref(), Some("gpt"));
        }
    }

    #[test]
    fn tables_that_lie_are_survived() {
        let mut b = gpt_image(512);
        put(&mut b, 512 + 80, &u32::MAX.to_le_bytes());
        put(&mut b, 1024 + 40, &u64::MAX.to_le_bytes());
        put(&mut b, 1024 + 2 * 128 + 32, &0u64.to_le_bytes());
        put(&mut b, 1024 + 2 * 128 + 40, &u64::MAX.to_le_bytes());
        assert!(probe_bytes(&b).filesystems.is_empty(), "neither fits in 64 bits");
        // A start past the end is reported and never read.
        let mut b = mbr_image();
        dos_entry(&mut b, 0, 0, 0x83, u32::MAX, u32::MAX);
        let c = probe_bytes(&b);
        assert_eq!(c.filesystems[0].start, u64::from(u32::MAX) * 512);
        assert_eq!(c.filesystems[0].filesystem, None);
        // A root directory whose clusters lead round.
        let mut b = fat32_image(None, b"NO NAME    ");
        put(&mut b, 1024 + 8, &2u32.to_le_bytes());
        assert_eq!(bare(&b).1, None);
    }

    /// Every image cut short, damaged where it means something, and noise.
    #[test]
    fn no_image_makes_it_panic() {
        let dir = Dir::new();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.0.join("fuzz"))
            .unwrap();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as usize % below
        };
        let check = |b: &[u8]| {
            file.set_len(0).unwrap();
            file.write_all_at(b, 0).unwrap();
            let c = probe(&file).unwrap();
            assert!(c.filesystems.len() <= 1 + 4 + 2 * MAX_LOGICAL.max(MAX_GPT as usize));
        };
        for image in images() {
            // The bytes that say something, and those right after them.
            let mut places: Vec<usize> = (0..image.len())
                .filter(|&i| image[i] != 0 || i > 0 && image[i - 1] != 0)
                .collect();
            places.extend(0..512.min(image.len()));
            for _ in 0..600 {
                let mut b = image.clone();
                for _ in 0..1 + random(6) {
                    let at = places[random(places.len())];
                    let width = [1, 2, 4, 8][random(4)].min(b.len() - at);
                    let fill = [0, 0xff, 0x7f, 0x80, 1, random(256) as u8][random(6)];
                    b[at..at + width].fill(fill);
                }
                if random(4) == 0 {
                    b.truncate(random(b.len() + 1));
                }
                check(&b);
            }
        }
        for _ in 0..300 {
            let len = random(16 << 10);
            let mut b: Vec<u8> = (0..len).map(|_| random(256) as u8).collect();
            if len >= 512 {
                b[510] = 0x55;
                b[511] = 0xaa;
            }
            check(&b);
        }
    }

    /// Run a tool, or say that its case is left out when it is not there.
    fn tool(program: &str, args: &[&str], stdin: &str) -> Option<String> {
        let found = ["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/opt/homebrew/sbin"]
            .iter()
            .map(|d| Path::new(d).join(program))
            .find(|p| p.exists());
        let Some(found) = found else {
            eprintln!("skipped: no {program} here");
            return None;
        };
        let mut child = Command::new(found)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A tool that takes no input may be gone before this is written.
        let _ = io::Write::write_all(&mut child.stdin.take().unwrap(), stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        // blkid says 2 for nothing found.
        assert!(
            out.status.success() || program == "blkid",
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(String::from_utf8(out.stdout).unwrap())
    }

    fn blkid(path: &Path, tag: &str, at: u64, size: u64) -> Option<Option<String>> {
        let (at, size) = (at.to_string(), size.to_string());
        let path = path.to_str().unwrap();
        let args = ["-p", "-O", &at, "-S", &size, "-s", tag, "-o", "value", path];
        let out = tool("blkid", &args, "")?;
        Some(Some(out.trim().to_string()).filter(|s| !s.is_empty()))
    }

    /// Everything found, against what blkid finds in the same places.
    fn agrees_with_blkid(path: &Path) -> Contents {
        let c = probe_path(path);
        for f in &c.filesystems {
            for (tag, ours) in [("TYPE", &f.filesystem), ("LABEL", &f.label), ("UUID", &f.uuid)] {
                // See hfsplus.
                if (tag, f.filesystem.as_deref()) == ("UUID", Some("hfsplus")) {
                    continue;
                }
                if let Some(theirs) = blkid(path, tag, f.start, f.size_bytes) {
                    assert_eq!(*ours, theirs, "{tag} of {f:?} in {}", path.display());
                }
            }
        }
        let size = fs::metadata(path).unwrap().len();
        if let Some(theirs) = blkid(path, "PTTYPE", 0, size) {
            let ours = c.partition_table.as_deref().map(|t| if t == "mbr" { "dos" } else { t });
            assert_eq!(ours, theirs.as_deref());
        }
        c
    }

    #[test]
    fn filesystems_as_their_tools_make_them() {
        let dir = Dir::new();
        let source = dir.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a"), "a").unwrap();
        let source = source.to_str().unwrap();
        // Tool, arguments with @ for the image, MiB, type, label.
        type Case<'a> = (&'a str, &'a [&'a str], u64, &'a str, Option<&'a str>);
        let cases: &[Case] = &[
            (
                "mkfs.ext2",
                &["-q", "-F", "-L", "old card", "@"],
                8,
                "ext2",
                Some("old card"),
            ),
            ("mkfs.ext3", &["-q", "-F", "@"], 16, "ext3", None),
            (
                "mkfs.ext4",
                &["-q", "-F", "-L", "az01-internal", "@"],
                16,
                "ext4",
                Some("az01-internal"),
            ),
            (
                "mkfs.vfat",
                &["-F", "12", "-n", "TWELVE", "@"],
                4,
                "vfat",
                Some("TWELVE"),
            ),
            (
                "mkfs.vfat",
                &["-F", "16", "-n", "SIX TEEN", "@"],
                32,
                "vfat",
                Some("SIX TEEN"),
            ),
            (
                "mkfs.vfat",
                &["-F", "32", "-n", "MUSIC", "@"],
                64,
                "vfat",
                Some("MUSIC"),
            ),
            ("mkfs.vfat", &["-F", "32", "@"], 64, "vfat", None),
            (
                "mkfs.vfat",
                &["-F", "32", "-S", "4096", "-n", "BIG", "@"],
                300,
                "vfat",
                Some("BIG"),
            ),
            ("mkfs.exfat", &["-L", "Müsic 1", "@"], 64, "exfat", Some("Müsic 1")),
            ("mkfs.exfat", &["@"], 64, "exfat", None),
            (
                "mkfs.ntfs",
                &["-F", "-Q", "-L", "Samples", "@"],
                32,
                "ntfs",
                Some("Samples"),
            ),
            (
                "mkfs.hfsplus",
                &["-v", "Mac Card", "@"],
                32,
                "hfsplus",
                Some("Mac Card"),
            ),
            ("mkfs.hfsplus", &["-s", "-v", "Case", "@"], 32, "hfsplus", Some("Case")),
            ("mkfs.btrfs", &["-q", "-L", "b tree", "@"], 256, "btrfs", Some("b tree")),
            ("mkfs.xfs", &["-q", "-L", "ex", "@"], 320, "xfs", Some("ex")),
            ("mkswap", &["-q", "-L", "swp", "@"], 8, "swap", Some("swp")),
            (
                "xorriso",
                &["-as", "mkisofs", "-quiet", "-J", "-V", "Disc_1", "-o", "@", source],
                0,
                "iso9660",
                Some("Disc_1"),
            ),
            (
                "mksquashfs",
                &[source, "@", "-quiet", "-no-progress"],
                0,
                "squashfs",
                None,
            ),
        ];
        for (i, (program, args, mib, kind, label)) in cases.iter().enumerate() {
            let path = dir.0.join(format!("{i}.img"));
            if *mib > 0 {
                dir.sparse(&format!("{i}.img"), mib << 20);
            }
            let args: Vec<&str> = args
                .iter()
                .map(|a| if *a == "@" { path.to_str().unwrap() } else { a })
                .collect();
            if tool(program, &args, "").is_none() {
                continue;
            }
            let c = agrees_with_blkid(&path);
            assert_eq!(c.filesystems.len(), 1, "{program}: {c:?}");
            let f = &c.filesystems[0];
            assert_eq!(
                (f.filesystem.as_deref(), f.label.as_deref()),
                (Some(*kind), *label),
                "{program}"
            );
            assert_eq!(f.uuid.is_some(), !["squashfs", "hfsplus"].contains(kind), "{program}");
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn tables_as_their_tools_make_them() {
        let dir = Dir::new();
        let mbr = dir.sparse("mbr", 64 << 20);
        let gpt = dir.sparse("gpt", 64 << 20);
        let small = dir.sparse("small", 8 << 20);
        let mbr_script = "label: dos\nlabel-id: 0xdeadbeef\n,8M,c\n,16M,E\n,8M\n,8M\n,4M\n,\n";
        let gpt_script = "label: gpt\n1: size=16M\n3: size=8M\n7: size=+\n";
        for (path, script, numbers) in [
            (&mbr, mbr_script, &[1, 3, 4, 5, 6][..]),
            (&gpt, gpt_script, &[1, 3, 7][..]),
        ] {
            let name = path.to_str().unwrap();
            if tool("sfdisk", &["-q", name], script).is_none() {
                return;
            }
            let c = probe_path(path);
            let n: Vec<u32> = c.filesystems.iter().filter_map(|f| f.partition).collect();
            assert_eq!(n, numbers);
            if tool("mkfs.ext4", &["-q", "-F", "-L", "inside", small.to_str().unwrap()], "").is_some() {
                let file = OpenOptions::new().write(true).open(path).unwrap();
                file.write_all_at(&fs::read(&small).unwrap(), c.filesystems[1].start)
                    .unwrap();
                let c = agrees_with_blkid(path);
                assert_eq!(c.filesystems[1].label.as_deref(), Some("inside"));
            }
            let args = ["-g", "-o", "NR,START,SECTORS,UUID", name];
            if let Some(out) = tool("partx", &args, "") {
                for f in &c.filesystems {
                    let line = out
                        .lines()
                        .map(|l| l.split_whitespace().collect::<Vec<_>>())
                        .find(|l| l[0] == f.partition.unwrap().to_string())
                        .unwrap();
                    assert_eq!(line[1], (f.start / 512).to_string());
                    assert_eq!(line[2], (f.size_bytes / 512).to_string());
                    assert_eq!(Some(line[3]), f.part_uuid.as_deref());
                }
            }
        }
        let other = dir.sparse("sgdisk", 64 << 20);
        let args = ["-n1:2048:+8M", "-n3:0:0", other.to_str().unwrap()];
        if tool("sgdisk", &args, "").is_some() {
            let c = agrees_with_blkid(&other);
            assert_eq!(c.partition_table.as_deref(), Some("gpt"));
            assert_eq!(c.filesystems.len(), 2);
        }
    }

    // ---- refusals ----

    fn code(r: Result<Image>) -> String {
        let e = r.unwrap_err();
        assert_eq!(
            e.status,
            if e.code == "drive_mounted" {
                crate::Status::Conflict
            } else {
                crate::Status::InvalidRequest
            }
        );
        assert!(e.details.is_some(), "{e:?}");
        e.code
    }

    #[test]
    fn a_raw_image_opens() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &ext_image(4, 0x42, 0));
        for direct in [false, true] {
            let image = open(&p, direct).unwrap();
            let m = fs::metadata(&p).unwrap();
            assert_eq!(image.path, p);
            assert_eq!(image.serial, serial_of(&p));
            assert_eq!((image.size, image.dev, image.ino), (4096, m.dev(), m.ino()));
            assert_eq!(image.contents, probe_path(&p));
            assert!(image.is_current());
            // SAFETY: both only read the flags of a descriptor image owns.
            let (status, fd) = unsafe {
                (
                    libc::fcntl(image.fd(), libc::F_GETFL),
                    libc::fcntl(image.fd(), libc::F_GETFD),
                )
            };
            assert_eq!(status & libc::O_ACCMODE, libc::O_RDONLY);
            assert_eq!(fd & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        // By a directory that is a link it is the same drive.
        symlink(&dir.0, dir.0.join("here")).unwrap();
        let image = open(&dir.0.join("here/usb.img"), true).unwrap();
        assert_eq!((image.path.clone(), image.serial.clone()), (p.clone(), serial_of(&p)));
        assert!(image.is_current());
    }

    #[test]
    fn what_is_not_a_raw_image_file_is_refused() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 1024]);
        assert_eq!(code(open(&dir.0.join("gone.img"), false)), "drive_missing");
        assert_eq!(code(open(&p.join("x"), false)), "drive_missing");
        let link = dir.0.join("link.img");
        symlink(&p, &link).unwrap();
        let e = open(&link, false).unwrap_err();
        assert_eq!(e.code, "drive_link");
        assert!(e.message.contains(p.to_str().unwrap()), "{e}");
        symlink(dir.0.join("nowhere"), dir.0.join("broken.img")).unwrap();
        assert_eq!(code(open(&dir.0.join("broken.img"), false)), "drive_link");
        let socket = dir.0.join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for other in [&dir.0, Path::new("/dev/null"), &socket] {
            assert_eq!(code(open(other, false)), "drive_not_a_file", "{other:?}");
        }
        for name in ["a b.img", "a,b.img", "a*.img", "a?.img", "a[b].img", "a\nb.img"] {
            assert_eq!(code(open(&dir.write(name, &[0; 512]), false)), "drive_path", "{name:?}");
        }
        // Linux takes any bytes for a name, macOS wants UTF-8.
        if cfg!(target_os = "linux") {
            let p = dir.0.join(std::ffi::OsStr::from_bytes(b"\xff.img"));
            fs::write(&p, [0; 512]).unwrap();
            assert_eq!(code(open(&p, false)), "drive_path");
        }
        assert_eq!(code(open(&dir.write("empty.img", b""), false)), "drive_size");
        assert_eq!(code(open(&dir.write("odd.img", &[0; 1000]), false)), "drive_size");
    }

    #[test]
    fn other_image_formats_are_refused_with_the_conversion() {
        let dir = Dir::new();
        let head = |at: usize, magic: &[u8]| {
            // An odd size, which must not hide what the file is.
            let mut b = vec![0u8; 1500];
            put(&mut b, at, magic);
            b
        };
        let cases = [
            (head(0, b"QFI\xfb\0\0\0\x03"), "qcow2"),
            (head(0, b"QFI\xfb\0\0\0\x01"), "qcow"),
            (head(0, b"KDMV"), "vmdk"),
            (head(0, b"COWD"), "vmdk"),
            (b"# Disk DescriptorFile\nversion=1\n".to_vec(), "vmdk"),
            (head(0, b"vhdxfile"), "vhdx"),
            (head(0, b"conectix"), "vpc"),
            (head(1500 - 512, b"conectix"), "vpc"),
            (head(1500 - 511, b"conectix"), "vpc"),
            (head(0x40, &[0x7f, 0x10, 0xda, 0xbe]), "vdi"),
            (head(0, b"QED\0"), "qed"),
            (head(0, b"WithoutFreeSpace"), "parallels"),
            (head(0, b"WithouFreSpacExt"), "parallels"),
        ];
        let p = dir.0.join("a$(id);b.img");
        for (body, format) in cases {
            fs::write(&p, body).unwrap();
            let e = open(&p, false).unwrap_err();
            assert_eq!(e.code, "drive_format");
            // The output is another name than the input's.
            let d = dir.0.display();
            let line = format!("qemu-img convert -f {format} -O raw '{d}/a$(id);b.img' '{d}/a$(id);b.raw'");
            assert!(e.message.ends_with(&line), "{e}");
        }
        dir.write("a$(id);b.raw", b"");
        let e = open(&p, false).unwrap_err();
        assert!(e.message.ends_with(";b.raw.img'"), "{e}");
        let q = dir.0.join("real.qcow2");
        if tool(
            "qemu-img",
            &["create", "-q", "-f", "qcow2", q.to_str().unwrap(), "1M"],
            "",
        )
        .is_some()
        {
            assert_eq!(code(open(&q, false)), "drive_format");
        }
        let q = dir.0.join("fixed.vhd");
        let args = [
            "create",
            "-q",
            "-f",
            "vpc",
            "-o",
            "subformat=fixed",
            q.to_str().unwrap(),
            "1M",
        ];
        if tool("qemu-img", &args, "").is_some() {
            assert_eq!(code(open(&q, false)), "drive_format");
        }
    }

    #[test]
    fn only_a_drive_written_directly_has_to_be_writable_and_have_one_name() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 1024]);
        fs::hard_link(&p, dir.0.join("other.img")).unwrap();
        assert!(open(&p, false).is_ok());
        assert_eq!(code(open(&p, true)), "drive_link");
        fs::remove_file(dir.0.join("other.img")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(open(&p, false).is_ok());
        // SAFETY: geteuid cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root can write anything");
            return;
        }
        let e = open(&p, true).unwrap_err();
        assert_eq!(e.code, "drive_not_writable");
        assert!(e.message.contains("--read-only-drive"));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(open(&p, false).unwrap_err().code, "io_error");
    }

    #[test]
    fn loop_devices_are_matched_by_name_and_by_file() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let other = dir.0.join("same.img");
        fs::hard_link(&p, &other).unwrap();
        let m = fs::metadata(&p).unwrap();
        let backing = dir.0.join("sys/loop3/loop");
        fs::create_dir_all(&backing).unwrap();
        fs::create_dir_all(dir.0.join("sys/loop0")).unwrap();
        let find = |ino| loop_device(&dir.0.join("sys"), &p, m.dev(), ino);
        assert_eq!(find(m.ino()), None);
        for (text, ino, found) in [
            (format!("{}\n", p.display()), 0, true),
            (format!("{} (deleted)\n", p.display()), 0, true),
            (format!("{}\n", other.display()), m.ino(), true),
            (format!("{}\n", other.display()), 0, false),
            ("/elsewhere\n".to_string(), m.ino(), false),
        ] {
            fs::write(backing.join("backing_file"), &text).unwrap();
            assert_eq!(find(ino).as_deref(), found.then_some("loop3"), "{text}");
        }
        assert_eq!(loop_device(&dir.0.join("no-sys"), &p, 0, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_filesystems_by_their_type() {
        for (magic, name) in [
            (0x6969, "NFS"),
            (0x517b, "SMB"),
            (0xff53_4d42, "SMB"),
            (0xfe53_4d42, "SMB"),
            (0x0102_1997, "9p"),
            (0x5346_414f, "AFS"),
            (0x6b41_4653, "AFS"),
            (0x00c3_6400, "Ceph"),
        ] {
            assert_eq!(network_name(magic), Some(name));
        }
        // tmpfs, btrfs, ext4 and xfs.
        for magic in [0x0102_1994, 0x9123_683e, 0xef53, 0x5846_5342] {
            assert_eq!(network_name(magic), None);
        }
    }

    // ---- an open image ----

    #[test]
    fn locks_between_two_opens() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let (a, b) = (open(&p, false).unwrap(), open(&p, false).unwrap());
        a.lock(false).unwrap();
        b.lock(false).unwrap();
        let busy = |i: &Image, exclusive| {
            let started = Instant::now();
            let e = i.lock(exclusive).unwrap_err();
            assert_eq!((e.status, e.code.as_str()), (crate::Status::Conflict, "drive_busy"));
            assert!(e.message.contains(p.to_str().unwrap()));
            assert!(started.elapsed() >= RETRY);
        };
        busy(&b, true);
        drop(a);
        // The kernel gives up b's shared lock when it fails to upgrade it.
        b.lock(true).unwrap();
        let c = open(&p, false).unwrap();
        busy(&c, true);
        busy(&c, false);
        // A copy of the descriptor keeps the lock, as QEMU's does.
        // SAFETY: dup gives a new descriptor, owned by the File alone.
        let copy = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(libc::dup(b.fd())) };
        drop(b);
        busy(&c, false);
        // One let go of while it is tried for is waited for.
        let wait = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(copy);
        });
        c.lock(true).unwrap();
        wait.join().unwrap();
    }

    #[test]
    fn a_file_put_in_its_place_is_noticed() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let image = open(&p, true).unwrap();
        fs::rename(&p, dir.0.join("away.img")).unwrap();
        assert!(!image.is_current());
        symlink(dir.0.join("away.img"), &p).unwrap();
        assert!(!image.is_current(), "the file itself, but by a link");
        fs::rename(dir.write("new.img", &[0; 512]), &p).unwrap();
        assert!(!image.is_current());
        fs::rename(dir.0.join("away.img"), &p).unwrap();
        assert!(image.is_current());
    }

    #[test]
    fn a_fingerprint_shows_what_changed() {
        let dir = Dir::new();
        let p = dir.sparse("card.img", 4 << 20);
        let write = |at: u64, b: &[u8]| {
            let f = OpenOptions::new().write(true).open(&p).unwrap();
            f.write_all_at(b, at).unwrap();
            let past = std::time::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789);
            f.set_modified(past).unwrap();
        };
        let mut table = vec![0u8; 512];
        dos_entry(&mut table, 0, 0, 0x83, 2048, 2048);
        dos_entry(&mut table, 0, 1, 0x83, 1 << 30, 2048);
        write(0, &table);
        let mut image = open(&p, true).unwrap();
        let was = image.fingerprint().unwrap();
        assert_eq!((was.size, was.mtime_ns), (4 << 20, 1_700_000_000_123_456_789));
        let mut head = vec![0u8; HEAD as usize];
        assert_eq!(was.partitions_sha256.len(), 2);
        assert_eq!(was.partitions_sha256[0], hex(&Sha256::digest(&head)));
        assert_eq!(was.partitions_sha256[1], hex(&Sha256::digest(b"")), "past the end");
        put(&mut head, 0, &table);
        assert_eq!(was.head_sha256, hex(&Sha256::digest(&head)));
        assert!(was.differences("qengine-0123456789ab", &was).is_empty());

        // A format of the partition does not touch the disk's head.
        write(1 << 20, &xfs_image());
        let now = image.fingerprint().unwrap();
        let m = was.differences("qengine-0123456789ab", &now);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].field, "drive.qengine-0123456789ab");
        assert_eq!(m[0].snapshot, json!({ "partitions_sha256": was.partitions_sha256 }));
        assert_eq!(m[0].current, json!({ "partitions_sha256": now.partitions_sha256 }));

        // The table is read again, not taken from when the image was opened.
        write(446 + 16, &[0; 16]);
        assert_eq!(image.fingerprint().unwrap().partitions_sha256.len(), 1);
        File::options().write(true).open(&p).unwrap().set_len(8 << 20).unwrap();
        let m = was.differences("s", &image.fingerprint().unwrap());
        let keys: Vec<&String> = m[0].snapshot.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["head_sha256", "mtime_ns", "partitions_sha256", "size"]);

        // Fields of a later version survive, and do not count as a change.
        let mut text = serde_json::to_value(&was).unwrap();
        text["later"] = json!(1);
        let read: Fingerprint = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), text);
        assert!(was.differences("s", &read).is_empty());
    }

    #[test]
    fn any_date_can_be_read() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let far = std::time::UNIX_EPOCH + Duration::from_secs(12_000_000_000);
        File::options().write(true).open(&p).unwrap().set_modified(far).unwrap();
        open(&p, false).unwrap().fingerprint().unwrap();
    }

    // ---- instances and IDs ----

    #[test]
    fn a_disk_of_qengines_own_is_refused() {
        let c = Checkout::new();
        let dir = Dir::new();
        let state = c.root.join("state");
        let check = |p: &Path| refuse_instance_disk(&c.repo, &state, &open(p, false).unwrap()).map_err(|e| e.code);
        let refused = Err("drive_is_instance_disk".to_string());

        let mine = dir.write("usb.img", &[0; 512]);
        assert_eq!(check(&mine), Ok(()));
        for under in [
            "build/instances/i",
            "build/layers/i/l",
            "build/snapshots/i/s",
            "state/x",
        ] {
            fs::create_dir_all(c.root.join(under)).unwrap();
            let p = c.root.join(under).join("some.bin");
            fs::write(&p, [0; 512]).unwrap();
            assert_eq!(check(&p), refused, "{under}");
        }
        // Another name for a disk, elsewhere on the same filesystem.
        let alias = c.root.join("alias.img");
        fs::hard_link(c.image("rootfs.img"), &alias).unwrap();
        assert_eq!(check(&alias), refused);

        // A disk kept elsewhere is found through instance.env.
        let kept = dir.write("kept.img", &[0; 512]);
        assert_eq!(check(&kept), Ok(()));
        let env = |text: &str| fs::write(c.image("instance.env"), text).unwrap();
        for key in ["ROOTFS_IMG", "DATA_IMG", "SD_IMG"] {
            env(&format!("{key}={}\n", kept.display()));
            assert_eq!(check(&kept), refused, "{key}");
        }
        let relative = c.root.join("beside.img");
        fs::write(&relative, [0; 512]).unwrap();
        assert_eq!(check(&relative), Ok(()));
        env("SD_IMG=beside.img\n");
        assert_eq!(check(&relative), refused);

        // One that does not parse does not hide what lies beside it.
        env("SD_IMG=$(echo x)\n");
        assert!(instance::read_env(&c.image("instance.env")).is_err());
        assert_eq!(check(&alias), refused);
        symlink(&kept, c.image("emmc.img")).unwrap();
        assert_eq!(check(&kept), refused);
        assert_eq!(check(&mine), Ok(()));
        fs::remove_file(c.image("instance.env")).unwrap();
        assert_eq!(check(&alias), refused);

        // The launcher's defaults, and build/ behind a link.
        fs::hard_link(&relative, c.root.join("build/data_disk.img")).unwrap();
        assert_eq!(check(&relative), refused);
        fs::rename(c.root.join("build"), dir.0.join("built")).unwrap();
        symlink(dir.0.join("built"), c.root.join("build")).unwrap();
        assert_eq!(check(&dir.0.join("built/layers/i/l/some.bin")), refused);
        // No instances at all is nothing to refuse.
        fs::remove_file(c.root.join("build")).unwrap();
        assert_eq!(check(&mine), Ok(()));
    }

    #[test]
    fn two_disks_with_one_id_are_refused() {
        let disk = |name: &str, ids: &[(Option<&str>, Option<&str>)]| {
            let filesystems = ids
                .iter()
                .map(|(uuid, part)| Filesystem {
                    uuid: uuid.map(str::to_string),
                    part_uuid: part.map(str::to_string),
                    ..Filesystem::default()
                })
                .collect();
            let contents = Contents {
                partition_table: None,
                filesystems,
            };
            (name.to_string(), contents)
        };
        let rootfs = disk("rootfs", &[(Some(UUID_TEXT), None)]);
        let stick = disk(
            "/me/usb.img",
            &[(None, Some("x-01")), (Some("1234-ABCD"), Some("x-02"))],
        );
        refuse_shared_ids(&[]).unwrap();
        refuse_shared_ids(&[rootfs.clone(), stick.clone()]).unwrap();
        // A hybrid ISO has its one filesystem twice, on the disk and in the
        // first partition.
        refuse_shared_ids(&[disk("iso", &[(Some("a"), None), (Some("a"), Some("p"))])]).unwrap();
        // Two kinds of ID never meet.
        refuse_shared_ids(&[stick.clone(), disk("b", &[(Some("x-01"), None)])]).unwrap();
        for (other, id) in [
            (disk("b", &[(None, None), (Some("1234-abcd"), None)]), "1234-abcd"),
            (disk("b", &[(None, Some("X-02"))]), "X-02"),
        ] {
            let e = refuse_shared_ids(&[rootfs.clone(), stick.clone(), other]).unwrap_err();
            assert_eq!(e.code, "drive_id_conflict");
            for part in ["/me/usb.img", "b and", id] {
                assert!(e.message.contains(part), "{e}");
            }
        }
    }

    // ---- what a process has open ----

    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A shell that opened files as `redirections` say, $1 being the drive and
    /// $2 another file, with the image itself as its standard input: the
    /// inherited descriptor, number 0. It then stops itself, since what a
    /// process has open cannot be read while it execs something to wait in.
    fn opener(image: &Image, other: &Path, redirections: &str) -> Running {
        let mut child = Command::new("sh")
            .args(["-c", &format!("exec {redirections}; echo ready; kill -STOP $$"), "sh"])
            .args([&image.path, other])
            .stdin(Stdio::from(image.file.try_clone().unwrap()))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 6];
        io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut ready).unwrap();
        Running(child)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_a_process_has_open_is_told_apart() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let other = dir.write("other.img", &[0; 512]);
        let image = open(&p, true).unwrap();
        let expect = |writable| Expected {
            path: image.path.clone(),
            dev: image.dev,
            ino: image.ino,
            writable,
            inherited: 0,
        };
        // Redirections, then what is said when it is to write and when not.
        let (absent, ro, rw) = ("has not opened", "only for reading", "for writing");
        for (redirections, direct, reading) in [
            ("5<\"$2\"", Some(absent), Some(absent)),
            ("5<\"$1\"", Some(ro), None),
            ("5<\"$1\" 6<\"$1\"", Some(ro), None),
            ("5<>\"$1\"", None, Some(rw)),
            ("5>>\"$1\"", None, Some(rw)),
            ("5<\"$1\" 6<>\"$1\" 7<\"$1\"", None, Some(rw)),
        ] {
            let child = opener(&image, &other, redirections);
            for (writable, wanted) in [(true, direct), (false, reading)] {
                let got = confirm_open(child.0.id() as i32, &[expect(writable)]);
                match wanted {
                    None => assert_eq!(got, Ok(()), "{redirections}"),
                    Some(w) => {
                        let e = got.unwrap_err();
                        assert!(e.contains(w) && e.contains(p.to_str().unwrap()), "{redirections}: {e}");
                    }
                }
            }
        }

        // Two drives at once, each held to its own.
        let second = open(&other, false).unwrap();
        let both = |writable| {
            let second = Expected {
                path: second.path.clone(),
                dev: second.dev,
                ino: second.ino,
                writable,
                inherited: 1,
            };
            [expect(true), second]
        };
        let child = opener(&image, &other, "5<>\"$1\" 6<\"$2\"");
        let pid = child.0.id() as i32;
        assert_eq!(confirm_open(pid, &both(false)), Ok(()));
        assert!(confirm_open(pid, &both(true)).unwrap_err().contains("other.img"));
        assert_eq!(confirm_open(pid, &[]), Ok(()));

        // The file is swapped, QEMU opens the new one, and then even with the
        // right one open as well it is not let through.
        fs::rename(&p, dir.0.join("away.img")).unwrap();
        fs::write(&p, [1; 512]).unwrap();
        let away = dir.0.join("away.img");
        for redirections in ["5<>\"$1\"", "5<>\"$2\" 6<\"$1\""] {
            let child = opener(&image, &away, redirections);
            let e = confirm_open(child.0.id() as i32, &[expect(true)]).unwrap_err();
            assert!(e.contains("another file"), "{e}");
            fs::remove_file(&p).unwrap();
            let e = confirm_open(child.0.id() as i32, &[expect(true)]).unwrap_err();
            assert!(e.contains("another file"), "deleted since: {e}");
            fs::write(&p, [1; 512]).unwrap();
        }

        let mut child = opener(&image, &other, "5<\"$1\"");
        let pid = child.0.id() as i32;
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(
            confirm_open(pid, &[expect(false)])
                .unwrap_err()
                .contains("cannot be read")
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn the_path_is_compared_again() {
        let dir = Dir::new();
        let p = dir.write("usb.img", &[0; 512]);
        let image = open(&p, true).unwrap();
        let child = opener(&image, &p, "5<>\"$1\"");
        let expected = [Expected {
            path: image.path.clone(),
            dev: image.dev,
            ino: image.ino,
            writable: true,
            inherited: 0,
        }];
        assert_eq!(confirm_open(child.0.id() as i32, &expected), Ok(()));
        fs::rename(dir.write("new.img", &[0; 512]), &p).unwrap();
        assert!(confirm_open(child.0.id() as i32, &expected).is_err());
    }
}
