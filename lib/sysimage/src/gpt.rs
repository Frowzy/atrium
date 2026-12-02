//! GUID partition tables (UEFI 2.10 §5.3): reading partitions by name, and
//! building a table for a new disk.

use crate::crc32::crc32;

pub const SECTOR: u64 = 512;
const ENTRIES: u64 = 128;
const ENTRY_SIZE: u64 = 128;

/// EFI System Partition.
pub const TYPE_ESP: [u8; 16] = guid(0xC12A7328, 0xF81F, 0x11D2, [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B]);
/// Atrium's own partition types (random, fixed).
pub const TYPE_ATRIUM_BOOT: [u8; 16] = guid(0x6B1E4D0A, 0x2F71, 0x4C8E, [0x9A, 0x33, 0x51, 0x7C, 0x0D, 0x18, 0xE2, 0x41]);
pub const TYPE_ATRIUM_SYSTEM: [u8; 16] = guid(0x6B1E4D0A, 0x2F71, 0x4C8E, [0x9A, 0x33, 0x51, 0x7C, 0x0D, 0x18, 0xE2, 0x42]);
pub const TYPE_ATRIUM_VAULT: [u8; 16] = guid(0x6B1E4D0A, 0x2F71, 0x4C8E, [0x9A, 0x33, 0x51, 0x7C, 0x0D, 0x18, 0xE2, 0x43]);

/// A GUID in its on-disk (mixed-endian) byte order.
pub const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]
}

/// Where the partition entries are, from the header at LBA 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub entries_lba: u64,
    pub count: u32,
    pub entry_size: u32,
}

/// Parses and checks a GPT header (LBA 1).
pub fn header(sector: &[u8]) -> Option<Table> {
    if sector.len() < 92 || &sector[0..8] != b"EFI PART" {
        return None;
    }
    let size = u32::from_le_bytes(sector[12..16].try_into().unwrap()) as usize;
    if !(92..=512).contains(&size) {
        return None;
    }
    let mut h = [0u8; 512];
    h[..size].copy_from_slice(&sector[..size]);
    let sum = u32::from_le_bytes(h[16..20].try_into().unwrap());
    h[16..20].fill(0);
    if crc32(&h[..size]) != sum {
        return None;
    }
    let t = Table {
        entries_lba: u64::from_le_bytes(sector[72..80].try_into().unwrap()),
        count: u32::from_le_bytes(sector[80..84].try_into().unwrap()),
        entry_size: u32::from_le_bytes(sector[84..88].try_into().unwrap()),
    };
    (t.entry_size >= 128 && t.count <= 1024).then_some(t)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    pub type_guid: [u8; 16],
    pub first: u64,
    pub last: u64,
}

impl Partition {
    pub fn sectors(&self) -> u64 {
        self.last + 1 - self.first
    }
}

fn name_matches(entry: &[u8], name: &str) -> bool {
    let units: [u16; 36] = core::array::from_fn(|i| u16::from_le_bytes([entry[56 + 2 * i], entry[57 + 2 * i]]));
    let len = units.iter().position(|u| *u == 0).unwrap_or(36);
    len == name.len() && name.bytes().zip(units.iter()).all(|(b, u)| *u == b as u16)
}

/// Finds a partition by name in the entry array.
pub fn find(entries: &[u8], t: &Table, name: &str) -> Option<Partition> {
    for i in 0..t.count as usize {
        let e = entries.get(i * t.entry_size as usize..i * t.entry_size as usize + 128)?;
        if e[0..16] == [0; 16] {
            continue;
        }
        if name_matches(e, name) {
            return Some(Partition {
                type_guid: e[0..16].try_into().unwrap(),
                first: u64::from_le_bytes(e[32..40].try_into().unwrap()),
                last: u64::from_le_bytes(e[40..48].try_into().unwrap()),
            });
        }
    }
    None
}

/// A partition to create: name, type, size in sectors.
pub struct NewPartition<'a> {
    pub name: &'a str,
    pub type_guid: [u8; 16],
    pub sectors: u64,
}

/// Builds the start (protective MBR, header, entries) and the end (backup
/// entries and header) of a GPT disk of `disk_sectors`. Partitions are laid
/// out from LBA 2048 in order; a size of 0 takes the rest. Returns the two
/// byte ranges and each partition's first LBA.
pub fn build(disk_sectors: u64, parts: &[NewPartition], disk_guid: [u8; 16]) -> (alloc::vec::Vec<u8>, alloc::vec::Vec<u8>, alloc::vec::Vec<u64>) {
    use alloc::vec;
    let entry_sectors = ENTRIES * ENTRY_SIZE / SECTOR;
    let last_usable = disk_sectors - 1 - entry_sectors - 1;
    let mut entries = vec![0u8; (ENTRIES * ENTRY_SIZE) as usize];
    let mut lba = 2048u64;
    let mut firsts = vec::Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let size = if p.sectors == 0 { last_usable + 1 - lba } else { p.sectors };
        let e = &mut entries[i * 128..i * 128 + 128];
        e[0..16].copy_from_slice(&p.type_guid);
        let mut unique = disk_guid;
        unique[15] ^= (i as u8).wrapping_add(1);
        e[16..32].copy_from_slice(&unique);
        e[32..40].copy_from_slice(&lba.to_le_bytes());
        e[40..48].copy_from_slice(&(lba + size - 1).to_le_bytes());
        for (j, b) in p.name.bytes().take(36).enumerate() {
            e[56 + 2 * j] = b;
        }
        firsts.push(lba);
        lba += size;
        lba = lba.div_ceil(2048) * 2048;
    }
    let entries_crc = crc32(&entries);
    let header = |current: u64, backup: u64, entries_at: u64| -> [u8; 512] {
        let mut h = [0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&current.to_le_bytes());
        h[32..40].copy_from_slice(&backup.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + entry_sectors).to_le_bytes());
        h[48..56].copy_from_slice(&last_usable.to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid);
        h[72..80].copy_from_slice(&entries_at.to_le_bytes());
        h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
        h[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let sum = crc32(&h[..92]);
        h[16..20].copy_from_slice(&sum.to_le_bytes());
        h
    };
    // Protective MBR: one partition of type 0xEE covering the disk.
    let mut start = vec![0u8; ((2 + entry_sectors) * SECTOR) as usize];
    let mbr = &mut start[446..462];
    mbr[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    mbr[4] = 0xEE;
    mbr[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    mbr[8..12].copy_from_slice(&1u32.to_le_bytes());
    mbr[12..16].copy_from_slice(&((disk_sectors - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    start[510] = 0x55;
    start[511] = 0xAA;
    start[512..1024].copy_from_slice(&header(1, disk_sectors - 1, 2));
    start[1024..].copy_from_slice(&entries);
    let mut end = entries.clone();
    end.extend_from_slice(&header(disk_sectors - 1, 1, disk_sectors - 1 - entry_sectors));
    (start, end, firsts)
}
