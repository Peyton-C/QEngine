//! A firmware image, inspected without extracting or building anything.
//!
//! The container headers name more than the file name does: an AZ0x image lists
//! the product codes it installs on, AZ01 a devicetree compatible string, and a
//! FIT image its payloads. Those are facts. The release and anything taken from
//! the file name are hints, since a file can be renamed. The guest architecture
//! and the device family are only certain once the rootfs is out, which is
//! new_instance.sh's job, so they are reported from the product registry with
//! that caveat or listed as unknown.

use crate::error::{Error, Result};
use crate::registry::Registry;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct Partition {
    pub name: String,
    pub kind: String,
    pub offset: u64,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Container {
    /// az0x, az01, fit, updater-zip, updater-exe, updater-7z, ext, or unknown.
    pub format: String,
    pub magic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Product codes the image says it installs on (AZ0x).
    pub product_codes: Vec<String>,
    /// Devicetree compatible strings (AZ01, FIT configurations).
    pub compatible: Vec<String>,
    pub partitions: Vec<Partition>,
    /// Whether a rootfs payload was found in the header.
    pub has_rootfs: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub product: String,
    pub name: String,
    pub family: String,
    pub arch: String,
    /// container when the image names the code, filename when only the name
    /// suggests it.
    pub evidence: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseHint {
    pub version: String,
    pub beta: Option<u32>,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct FirmwareReport {
    pub path: std::path::PathBuf,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub container: Container,
    pub release: Option<ReleaseHint>,
    pub targets: Vec<Target>,
    /// Facts this inspection cannot establish, each with what would.
    pub unknowns: Vec<String>,
    pub warnings: Vec<String>,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn cstr(b: &[u8], o: usize) -> Option<String> {
    let rest = b.get(o..)?;
    let end = rest.iter().position(|&c| c == 0)?;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

fn bad(format: &str, msg: &str) -> Error {
    Error::invalid("firmware_unreadable", format!("{format} header: {msg}"))
}

/// The AZ0x header, as extract_az0x_rootfs.py reads it, plus the build tag,
/// description and device names the extractor has no use for.
fn az0x(f: &mut File, size: u64) -> Result<Container> {
    let mut head = vec![0u8; 0x38];
    f.read_exact(&mut head).map_err(|_| bad("AZ0x", "truncated"))?;
    let version = u32le(&head, 4);
    let strings_offset = u32le(&head, 12) as usize;
    let devices_offset = u32le(&head, 20) as usize;
    let parts_offset = u32le(&head, 24) as usize;
    let parts_end = u32le(&head, 28) as usize;
    let strings_len = u32le(&head, 32) as usize;
    let device_count = head[0x24] as usize;
    let part_count = head[0x26] as usize;
    if version != 1 {
        return Err(bad("AZ0x", &format!("unsupported version {version}")));
    }
    // The header is 0x38 bytes and every table follows it; the tables are a few
    // hundred bytes in every image seen, so anything past 1 MiB is not an AZ0x.
    if strings_offset < 0x38
        || devices_offset != strings_offset + strings_len
        || parts_offset != devices_offset + device_count * 8
        || parts_end != parts_offset + part_count * 0x40
        || parts_end > 1 << 20
        || parts_end as u64 > size
    {
        return Err(bad("AZ0x", "table bounds are inconsistent"));
    }
    let mut table = vec![0u8; parts_end];
    f.seek(SeekFrom::Start(0))
        .and_then(|_| f.read_exact(&mut table))
        .map_err(|_| bad("AZ0x", "truncated"))?;
    let strings = &table[strings_offset..devices_offset];
    let mut c = Container {
        format: "az0x".into(),
        build_tag: cstr(strings, u32le(&table, 0x30) as usize),
        description: cstr(strings, u32le(&table, 0x34) as usize),
        ..Default::default()
    };
    for i in 0..device_count {
        if let Some(name) = cstr(strings, u32le(&table, devices_offset + i * 8 + 4) as usize) {
            c.product_codes.push(name);
        }
    }
    for i in 0..part_count {
        let d = &table[parts_offset + i * 0x40..parts_offset + (i + 1) * 0x40];
        let kind = String::from_utf8_lossy(&d[..4]).into_owned();
        let name = cstr(strings, u32le(d, 24) as usize).unwrap_or_default();
        c.partitions.push(Partition {
            name,
            kind,
            offset: u64le(d, 8),
            size: u64le(d, 16),
            compression: None,
        });
    }
    c.has_rootfs = Some(c.partitions.iter().any(|p| p.kind == "PART" && p.name == "rootfs"));
    Ok(c)
}

struct Fields<'a> {
    f: &'a mut BufReader<File>,
}

impl Fields<'_> {
    fn u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.f.read_exact(&mut b).map_err(|_| bad("AZ01", "truncated"))?;
        Ok(u32::from_le_bytes(b))
    }

    fn blob(&mut self, pad_nul: bool) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        if len > 1 << 20 {
            return Err(bad("AZ01", "field too long"));
        }
        let padded = if pad_nul { (len + 4) & !3 } else { (len + 3) & !3 };
        let mut b = vec![0u8; padded];
        self.f.read_exact(&mut b).map_err(|_| bad("AZ01", "truncated"))?;
        b.truncate(len);
        Ok(b)
    }

    fn string(&mut self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.blob(true)?).into_owned())
    }

    fn pos(&mut self) -> u64 {
        self.f.stream_position().unwrap_or(0)
    }
}

/// The AZ01 header and record list, as extract_az01_rootfs.py documents them.
/// A record list the reader cannot follow is a warning, not a failure: the
/// header's facts still stand, and extract_az01_rootfs.py would stop at the same
/// place.
fn az01(file: File, size: u64, warnings: &mut Vec<String>) -> Result<Container> {
    let mut r = BufReader::new(file);
    r.seek(SeekFrom::Start(4)).map_err(|_| bad("AZ01", "truncated"))?;
    let mut f = Fields { f: &mut r };
    let version = f.u32()?;
    let header_len = f.u32()? as u64;
    if version != 1 {
        return Err(bad("AZ01", &format!("unsupported version {version}")));
    }
    let mut c = Container {
        format: "az01".into(),
        ..Default::default()
    };
    c.build_tag = Some(f.string()?);
    for _ in 0..f.u32()?.min(256) {
        c.compatible.push(f.string()?);
    }
    for _ in 0..f.u32()?.min(256) {
        f.u32()?;
    }
    c.description = Some(f.string()?);
    if f.pos() != header_len {
        return Err(bad("AZ01", "header length does not match its fields"));
    }
    if let Err(e) = az01_records(&mut f, header_len, size, &mut c) {
        warnings.push(format!(
            "{}; extract_az01_rootfs.py stops at the same record",
            e.message
        ));
        c.has_rootfs = None;
    } else {
        c.has_rootfs = Some(c.partitions.iter().any(|p| p.name == "rootfs"));
    }
    Ok(c)
}

fn az01_records(f: &mut Fields, header_len: u64, size: u64, c: &mut Container) -> Result<()> {
    let mut pos = header_len;
    for _ in 0..64 {
        if pos.checked_add(16).is_none_or(|end| end > size) {
            return Err(bad("AZ01", "no EOF record"));
        }
        f.f.seek(SeekFrom::Start(pos)).map_err(|_| bad("AZ01", "truncated"))?;
        let mut kind = [0u8; 4];
        f.f.read_exact(&mut kind).map_err(|_| bad("AZ01", "truncated"))?;
        let record_len = f.u32()? as u64;
        let data_size = f.u32()? as u64 | (f.u32()? as u64) << 32;
        if &kind == b"EOF\0" {
            break;
        }
        if &kind != b"PART" {
            return Err(bad("AZ01", &format!("unknown record {} at 0x{pos:x}", hex(&kind))));
        }
        let name = f.string()?;
        let compression = f.string()?;
        let start = pos
            .checked_add(record_len)
            .filter(|s| s.checked_add(data_size).is_some_and(|end| end <= size))
            .ok_or_else(|| bad("AZ01", &format!("record at 0x{pos:x} runs past the end of the image")))?;
        c.partitions.push(Partition {
            name,
            kind: "PART".into(),
            offset: start,
            size: data_size,
            compression: Some(compression),
        });
        pos = (start + data_size).div_ceil(8) * 8;
    }
    Ok(())
}

/// A FIT image's description, payload nodes and configuration compatibles,
/// walking the devicetree structure and seeking over large property values.
fn fit(file: File, size: u64) -> Result<Container> {
    let mut r = BufReader::new(file);
    let mut h = [0u8; 40];
    r.read_exact(&mut h).map_err(|_| bad("FIT", "truncated"))?;
    let be = |o: usize| u32::from_be_bytes(h[o..o + 4].try_into().unwrap()) as u64;
    let (off_struct, off_strings, size_strings, size_struct) = (be(8), be(12), be(32), be(36));
    if off_struct + size_struct > size || off_strings + size_strings > size || size_strings > 1 << 20 || off_struct < 40
    {
        return Err(bad("FIT", "block offsets lie outside the file"));
    }
    let mut strings = vec![0u8; size_strings as usize];
    r.seek(SeekFrom::Start(off_strings))
        .and_then(|_| r.read_exact(&mut strings))
        .map_err(|_| bad("FIT", "truncated"))?;
    r.seek(SeekFrom::Start(off_struct))
        .map_err(|_| bad("FIT", "truncated"))?;
    let mut c = Container {
        format: "fit".into(),
        ..Default::default()
    };
    let mut path: Vec<String> = Vec::new();
    let mut pos = off_struct;
    let end = off_struct + size_struct;
    let mut current: Option<Partition> = None;
    let read_u32 = |r: &mut BufReader<File>| -> Result<u32> {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).map_err(|_| bad("FIT", "truncated"))?;
        Ok(u32::from_be_bytes(b))
    };
    while pos < end {
        let token = read_u32(&mut r)?;
        pos += 4;
        match token {
            1 => {
                let mut name = Vec::new();
                loop {
                    let mut b = [0u8; 4];
                    r.read_exact(&mut b).map_err(|_| bad("FIT", "truncated"))?;
                    pos += 4;
                    if let Some(z) = b.iter().position(|&x| x == 0) {
                        name.extend_from_slice(&b[..z]);
                        break;
                    }
                    name.extend_from_slice(&b);
                }
                path.push(String::from_utf8_lossy(&name).into_owned());
                if path.len() == 3 && path[1] == "images" {
                    current = Some(Partition {
                        name: path[2].clone(),
                        kind: "image".into(),
                        offset: 0,
                        size: 0,
                        compression: None,
                    });
                }
            }
            2 => {
                if path.len() == 3
                    && let Some(p) = current.take()
                {
                    c.partitions.push(p);
                }
                path.pop();
            }
            3 => {
                let len = read_u32(&mut r)? as u64;
                let nameoff = read_u32(&mut r)? as usize;
                pos += 8;
                let prop = cstr(&strings, nameoff).unwrap_or_default();
                let value_pos = pos;
                let padded = (len + 3) & !3;
                if len <= 4096 {
                    let mut v = vec![0u8; padded as usize];
                    r.read_exact(&mut v).map_err(|_| bad("FIT", "truncated"))?;
                    v.truncate(len as usize);
                    let text = || String::from_utf8_lossy(v.split(|&b| b == 0).next().unwrap_or(&[])).into_owned();
                    match (path.len(), prop.as_str()) {
                        (1, "description") => c.description = Some(text()),
                        (3, "description") if path[1] == "configurations" => c.compatible.push(text()),
                        (3, "compatible") if path[1] == "configurations" => {
                            c.compatible.extend(
                                v.split(|&b| b == 0)
                                    .filter(|s| !s.is_empty())
                                    .map(|s| String::from_utf8_lossy(s).into_owned()),
                            );
                        }
                        (3, "compression") => {
                            if let Some(p) = current.as_mut() {
                                p.compression = Some(text());
                            }
                        }
                        (3, "partition") => {
                            if let Some(p) = current.as_mut() {
                                p.name = text();
                            }
                        }
                        (3, "data-size") if v.len() == 4 => {
                            if let Some(p) = current.as_mut() {
                                p.size = u32::from_be_bytes(v[..4].try_into().unwrap()) as u64;
                            }
                        }
                        _ => {}
                    }
                } else {
                    if path.len() == 3
                        && prop == "data"
                        && let Some(p) = current.as_mut()
                    {
                        p.offset = value_pos;
                        p.size = len;
                    }
                    r.seek(SeekFrom::Current(padded as i64))
                        .map_err(|_| bad("FIT", "truncated"))?;
                }
                pos += padded;
            }
            4 => {}
            9 => break,
            _ => return Err(bad("FIT", "unknown structure token")),
        }
    }
    c.has_rootfs = Some(c.partitions.iter().any(|p| p.name == "rootfs"));
    Ok(c)
}

/// The release a file name carries, after the product's own prefix so
/// PRIME41.6.0BETA2 reads as 1.6.0 beta 2. As the experimental UI read it.
pub fn release_from_name(filename: &str, prefix_len: usize) -> Option<ReleaseHint> {
    let rest = &filename[prefix_len.min(filename.len())..];
    let bytes = rest.as_bytes();
    let mut best: Option<(usize, String)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_digit()) {
            let mut j = i;
            let mut groups = 1;
            while j < bytes.len() {
                if bytes[j].is_ascii_digit() {
                    j += 1;
                } else if (bytes[j] == b'.' || bytes[j] == b'_')
                    && j + 1 < bytes.len()
                    && bytes[j + 1].is_ascii_digit()
                    && groups < 4
                {
                    groups += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if groups >= 2 {
                let separated = i == 0 || matches!(bytes[i - 1], b'-' | b'_' | b' ' | b'v');
                let v = rest[i..j].replace('_', ".");
                if separated || best.is_none() {
                    let rank = if separated { 0 } else { 1 };
                    if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                        best = Some((rank, v));
                    }
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    let (_, version) = best?;
    let lower = rest.to_ascii_lowercase();
    let beta = lower.find("beta").and_then(|b| {
        let digits: String = lower[b + 4..]
            .trim_start_matches(['-', '.', ' '])
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().ok()
    });
    Some(ReleaseHint {
        version,
        beta,
        source: "filename",
    })
}

pub fn inspect(path: &Path, registry: &Registry, digest: bool) -> Result<FirmwareReport> {
    let meta = std::fs::metadata(path).map_err(|e| {
        Error::invalid("firmware_not_found", format!("cannot read {}: {e}", path.display()))
            .with_details(serde_json::json!({ "path": path }))
    })?;
    if !meta.is_file() {
        return Err(Error::invalid(
            "firmware_not_found",
            format!("{} is not a file", path.display()),
        ));
    }
    let size = meta.len();
    let mut f = File::open(path).map_err(|e| Error::io("opening", path, e))?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic).map_err(|e| Error::io("reading", path, e))?;
    let magic_hex = hex(&magic[..n]);
    f.seek(SeekFrom::Start(0)).map_err(|e| Error::io("reading", path, e))?;
    let mut warnings = Vec::new();
    let mut container = match &magic[..n] {
        b"AZ0x" => az0x(&mut f, size)?,
        b"AZ01" => az01(
            f.try_clone().map_err(|e| Error::io("reading", path, e))?,
            size,
            &mut warnings,
        )?,
        [0xd0, 0x0d, 0xfe, 0xed] => fit(f.try_clone().map_err(|e| Error::io("reading", path, e))?, size)?,
        [b'P', b'K', 3, 4] => Container {
            format: "updater-zip".into(),
            ..Default::default()
        },
        [b'M', b'Z', ..] => Container {
            format: "updater-exe".into(),
            ..Default::default()
        },
        [b'7', b'z', 0xbc, 0xaf] => Container {
            format: "updater-7z".into(),
            ..Default::default()
        },
        _ => {
            let mut c = Container {
                format: "unknown".into(),
                ..Default::default()
            };
            if crate::ext4::read_superblock(path).is_some() {
                c.format = "ext".into();
                warnings
                    .push("this is a filesystem image, not an update; new_instance.sh takes the update image".into());
            }
            c
        }
    };
    container.magic = magic_hex;

    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut targets = Vec::new();
    for code in &container.product_codes {
        match registry.product(code) {
            Some(p) => targets.push(Target {
                product: p.code.clone(),
                name: p.name.clone(),
                family: p.family.clone(),
                arch: p.arch.clone(),
                evidence: "container",
            }),
            None => warnings.push(format!("the image names {code}, which is not in the product registry")),
        }
    }
    // AZ01 and FIT name the board as inmusic,<code>, ada2 for Force.
    for compat in &container.compatible {
        let Some(code) = compat.strip_prefix("inmusic,") else {
            continue;
        };
        if let Some(p) = registry.product(&code.to_ascii_uppercase())
            && !targets.iter().any(|t: &Target| t.product == p.code)
        {
            targets.push(Target {
                product: p.code.clone(),
                name: p.name.clone(),
                family: p.family.clone(),
                arch: p.arch.clone(),
                evidence: "container",
            });
        }
    }
    let by_name = registry.products_for_filename(&filename);
    if targets.is_empty() {
        for p in &by_name {
            targets.push(Target {
                product: p.code.clone(),
                name: p.name.clone(),
                family: p.family.clone(),
                arch: p.arch.clone(),
                evidence: "filename",
            });
        }
    }
    let prefix_len = by_name
        .iter()
        .flat_map(|p| p.image_prefixes.iter())
        .filter(|pre| filename.to_ascii_lowercase().starts_with(&pre.to_ascii_lowercase()))
        .map(|p| p.len())
        .max()
        .unwrap_or(0);
    let release = release_from_name(&filename, prefix_len);

    let mut unknowns = Vec::new();
    let mut arches: Vec<&str> = targets.iter().map(|t| t.arch.as_str()).collect();
    arches.sort();
    arches.dedup();
    if arches.len() != 1 || targets.iter().all(|t| t.evidence == "filename") {
        unknowns.push("architecture: read from the rootfs's dynamic loader once new_instance.sh extracts it".into());
    }
    if targets.is_empty() {
        unknowns.push("family: identified by the rootfs markers in families.txt once extracted".into());
    }
    unknowns.push("release: the file name is a hint, the rootfs's Engine or app binary is the record".into());
    if container.format.starts_with("updater") {
        unknowns.push("container: an updater carries the update image inside; extract_updater.py unpacks it".into());
    }
    if container.format == "unknown" {
        warnings.push(
            "not a container QEngine reads: plain FIT, AZ01, AZ0x, or a Mac .app zip or Windows .exe updater".into(),
        );
    }

    let sha256 = if digest {
        let mut h = Sha256::new();
        let mut r = BufReader::with_capacity(1 << 20, File::open(path).map_err(|e| Error::io("opening", path, e))?);
        std::io::copy(&mut r, &mut h).map_err(|e| Error::io("reading", path, e))?;
        Some(hex(&h.finalize()))
    } else {
        None
    };

    Ok(FirmwareReport {
        path: path.to_path_buf(),
        size,
        sha256,
        container,
        release,
        targets,
        unknowns,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in the system temp directory, removed on drop.
    mod tempfile_path {
        pub struct Path(std::path::PathBuf);
        impl Path {
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for Path {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        pub fn write(bytes: &[u8]) -> Path {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "qengine-fw-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::write(&p, bytes).unwrap();
            Path(p)
        }
    }

    fn write(bytes: &[u8]) -> tempfile_path::Path {
        tempfile_path::write(bytes)
    }

    #[test]
    fn malformed_headers_are_errors_not_panics() {
        let r = Registry::load(None).unwrap();
        let mut az0x = b"AZ0x".to_vec();
        az0x.extend_from_slice(&1u32.to_le_bytes());
        az0x.resize(0x38, 0);
        let mut big = az0x.clone();
        big[12..16].copy_from_slice(&0x38u32.to_le_bytes());
        big[20..24].copy_from_slice(&0x38u32.to_le_bytes());
        big[24..28].copy_from_slice(&0x38u32.to_le_bytes());
        big[0x26] = 255;
        big[28..32].copy_from_slice(&(0x38u32 + 255 * 0x40).to_le_bytes());
        let mut az01 = b"AZ01".to_vec();
        az01.extend_from_slice(&1u32.to_le_bytes());
        az01.extend_from_slice(&u32::MAX.to_le_bytes());
        az01.resize(64, 0xff);
        let mut fit = vec![0xd0, 0x0d, 0xfe, 0xed];
        fit.resize(40, 0xff);
        for (name, bytes) in [
            ("az0x zeros", az0x),
            ("az0x past end", big),
            ("az01", az01),
            ("fit", fit),
        ] {
            let f = write(&bytes);
            match inspect(f.path(), &r, false) {
                Ok(rep) => assert!(!rep.warnings.is_empty() || rep.container.has_rootfs.is_none(), "{name}"),
                Err(e) => assert_eq!(e.code, "firmware_unreadable", "{name}"),
            }
        }
    }

    #[test]
    fn release_hints() {
        let r = |n: &str, p: usize| release_from_name(n, p).map(|h| (h.version, h.beta));
        assert_eq!(r("PRIME4G2-5.3.0-Update.img", 8), Some(("5.3.0".into(), None)));
        assert_eq!(
            r("SYSTEMONE-5.1.0-beta.8+65da3bedae-Update.img", 9),
            Some(("5.1.0".into(), Some(8)))
        );
        assert_eq!(r("PRIME41.6.0BETA2.img", 6), Some(("1.6.0".into(), Some(2))));
        assert_eq!(
            r("HeadRush Prime 5.2.0 Firmware Updater - Mac.zip", 14),
            Some(("5.2.0".into(), None))
        );
        assert_eq!(r("Force-3.5.0.54-update.img", 0), Some(("3.5.0.54".into(), None)));
        assert_eq!(r("nothing.img", 0), None);
    }
}
