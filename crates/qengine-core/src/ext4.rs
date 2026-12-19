//! The ext2/3/4 superblock fields inspection needs, read without e2fsprogs.
//!
//! run_qemu.sh reads the root filesystem UUID with dumpe2fs at every boot and
//! ignores ROOT_UUID in instance.env; reading the same bytes here lets inspection
//! report what the launcher will pass as root=UUID=.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const SUPERBLOCK_OFFSET: u64 = 1024;
const MAGIC_OFFSET: usize = 0x38;
const UUID_OFFSET: usize = 0x68;
const LABEL_OFFSET: usize = 0x78;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub uuid: String,
    pub label: String,
}

/// None when the file is not an ext filesystem or cannot be read.
pub fn read_superblock(path: &Path) -> Option<Superblock> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(SUPERBLOCK_OFFSET)).ok()?;
    let mut sb = [0u8; 256];
    file.read_exact(&mut sb).ok()?;
    parse(&sb)
}

pub fn parse(sb: &[u8]) -> Option<Superblock> {
    if sb.len() < LABEL_OFFSET + 16 || sb[MAGIC_OFFSET..MAGIC_OFFSET + 2] != [0x53, 0xef] {
        return None;
    }
    let u = &sb[UUID_OFFSET..UUID_OFFSET + 16];
    let hex: String = u.iter().map(|b| format!("{b:02x}")).collect();
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    let label = sb[LABEL_OFFSET..LABEL_OFFSET + 16]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as char)
        .collect();
    Some(Superblock { uuid, label })
}

/// A minimal superblock carrying this UUID, for test fixtures.
pub fn fake_superblock(uuid: &str) -> Vec<u8> {
    let mut img = vec![0u8; 4096];
    img[1024 + MAGIC_OFFSET] = 0x53;
    img[1024 + MAGIC_OFFSET + 1] = 0xef;
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    for i in 0..16 {
        img[1024 + UUID_OFFSET + i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let img = fake_superblock("7c54c072-43bb-4669-b51d-01df187ce540");
        let sb = parse(&img[1024..]).unwrap();
        assert_eq!(sb.uuid, "7c54c072-43bb-4669-b51d-01df187ce540");
        assert!(parse(&[0u8; 256]).is_none());
    }
}
