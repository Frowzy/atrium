//! FAT12/16/32 with VFAT long file names, written from Microsoft's FAT
//! specification (fatgen103). Atrium has no filesystem of its own; FAT is
//! only an import/export codec for foreign media such as USB sticks.
//! Reading is here; writing (export) is in `write.rs`.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub const SECTOR: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    NotFat,
    Corrupt,
    TooLarge,
    /// No room left on the volume (or in a fixed root directory).
    Full,
}

pub trait Disk {
    /// Reads whole 512-byte sectors.
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error>;
}

/// A disk that can also be written (for export).
pub trait DiskMut: Disk {
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

mod write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Full path from the volume root, '/'-separated, without a leading '/'.
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
    pub cluster: u32,
    /// (year, month, day, hour, minute, second)
    pub modified: Option<(u16, u8, u8, u8, u8, u8)>,
}

impl Entry {
    /// "YYYY-MM-DDTHH:MM:SS" for the last-modified time, if valid.
    pub fn modified_iso(&self) -> Option<String> {
        let (y, mo, d, h, mi, s) = self.modified?;
        Some(alloc::format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}"))
    }
}

enum Root {
    Fixed { sector: u64, count: u64 },
    Cluster(u32),
}

pub struct Volume<D: Disk> {
    disk: D,
    /// Partition start in 512-byte sectors.
    start: u64,
    bps: u64,
    spc: u64,
    fat_type: FatType,
    fat: Vec<u8>,
    first_data: u64,
    clusters: u32,
    root: Root,
    pub label: String,
    /// Where the FATs are (in `bps` sectors), how many, and how big.
    fat_start: u64,
    nfats: u64,
    fat_size: u64,
    /// FAT32's FSInfo sector, if any.
    fsinfo: Option<u64>,
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn looks_like_bpb(s: &[u8]) -> bool {
    let bps = le16(s, 11);
    let spc = s[13];
    (s[0] == 0xEB || s[0] == 0xE9)
        && matches!(bps, 512 | 1024 | 2048 | 4096)
        && spc.is_power_of_two()
        && le16(s, 14) >= 1
        && s[16] >= 1
}

fn short_name(raw: &[u8], nt_flags: u8) -> String {
    let mut base: String = raw[..8].iter().map(|&b| b as char).collect::<String>().trim_end().into();
    let mut ext: String = raw[8..11].iter().map(|&b| b as char).collect::<String>().trim_end().into();
    if base.starts_with('\u{5}') {
        base.replace_range(..1, "\u{e5}");
    }
    if nt_flags & 0x08 != 0 {
        base = base.to_lowercase();
    }
    if nt_flags & 0x10 != 0 {
        ext = ext.to_lowercase();
    }
    if ext.is_empty() { base } else { alloc::format!("{base}.{ext}") }
}

fn lfn_checksum(raw: &[u8]) -> u8 {
    raw[..11].iter().fold(0u8, |sum, &c| ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(c))
}

impl<D: Disk> Volume<D> {
    pub fn open(mut disk: D) -> Result<Self, Error> {
        let mut s0 = [0u8; SECTOR];
        disk.read(0, &mut s0)?;
        if s0[510..512] != [0x55, 0xAA] {
            return Err(Error::NotFat);
        }
        let start = if looks_like_bpb(&s0) {
            0
        } else {
            // MBR: first partition with a FAT type code.
            (0..4)
                .map(|i| &s0[446 + 16 * i..462 + 16 * i])
                .find(|p| matches!(p[4], 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E))
                .map(|p| le32(p, 8) as u64)
                .ok_or(Error::NotFat)?
        };
        let mut bs = [0u8; SECTOR];
        disk.read(start, &mut bs)?;
        if !looks_like_bpb(&bs) {
            return Err(Error::NotFat);
        }
        let bps = le16(&bs, 11) as u64;
        let spc = bs[13] as u64;
        let reserved = le16(&bs, 14) as u64;
        let nfats = bs[16] as u64;
        let root_entries = le16(&bs, 17) as u64;
        let total = if le16(&bs, 19) != 0 { le16(&bs, 19) as u64 } else { le32(&bs, 32) as u64 };
        let fat_size = if le16(&bs, 22) != 0 { le16(&bs, 22) as u64 } else { le32(&bs, 36) as u64 };
        let root_sectors = (root_entries * 32).div_ceil(bps);
        let first_data = reserved + nfats * fat_size + root_sectors;
        if total <= first_data || fat_size == 0 {
            return Err(Error::Corrupt);
        }
        let clusters = ((total - first_data) / spc) as u32;
        let fat_type = if clusters < 4085 {
            FatType::Fat12
        } else if clusters < 65525 {
            FatType::Fat16
        } else {
            FatType::Fat32
        };
        let fat_bytes = fat_size * bps;
        if fat_bytes > 32 << 20 {
            return Err(Error::TooLarge);
        }
        let mut fat = vec![0u8; fat_bytes as usize];
        let scale = bps / SECTOR as u64;
        disk.read(start + reserved * scale, &mut fat)?;
        let (root, label_at) = match fat_type {
            FatType::Fat32 => (Root::Cluster(le32(&bs, 44)), 71),
            _ => (Root::Fixed { sector: reserved + nfats * fat_size, count: root_sectors }, 43),
        };
        let label = String::from_utf8_lossy(&bs[label_at..label_at + 11]).trim_end().into();
        let fsinfo = (fat_type == FatType::Fat32).then(|| le16(&bs, 48) as u64).filter(|s| *s != 0 && *s != 0xFFFF);
        Ok(Volume { disk, start, bps, spc, fat_type, fat, first_data, clusters, root, label, fat_start: reserved, nfats, fat_size, fsinfo })
    }

    pub fn fat_type(&self) -> FatType {
        self.fat_type
    }

    fn next_cluster(&self, n: u32) -> Option<u32> {
        let n = n as usize;
        let v = match self.fat_type {
            FatType::Fat12 => {
                let o = n + n / 2;
                let w = u16::from_le_bytes([*self.fat.get(o)?, *self.fat.get(o + 1)?]) as u32;
                let v = if n % 2 == 1 { w >> 4 } else { w & 0xFFF };
                if v >= 0xFF7 { return None } else { v }
            }
            FatType::Fat16 => {
                let v = u16::from_le_bytes([*self.fat.get(2 * n)?, *self.fat.get(2 * n + 1)?]) as u32;
                if v >= 0xFFF7 { return None } else { v }
            }
            FatType::Fat32 => {
                let v = u32::from_le_bytes(self.fat.get(4 * n..4 * n + 4)?.try_into().ok()?) & 0x0FFF_FFFF;
                if v >= 0x0FFF_FFF7 { return None } else { v }
            }
        };
        (v >= 2 && v < self.clusters + 2).then_some(v)
    }

    /// The cluster chain starting at `first` (loop-safe).
    fn chain(&self, first: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut c = first;
        if c < 2 {
            return out;
        }
        while out.len() <= self.clusters as usize {
            out.push(c);
            match self.next_cluster(c) {
                Some(n) => c = n,
                None => break,
            }
        }
        out
    }

    fn cluster_bytes(&self) -> usize {
        (self.spc * self.bps) as usize
    }

    fn read_cluster(&mut self, c: u32, buf: &mut [u8]) -> Result<(), Error> {
        let sector = self.first_data + (c as u64 - 2) * self.spc;
        let scale = self.bps / SECTOR as u64;
        self.disk.read(self.start + sector * scale, buf)
    }

    fn dir_bytes(&mut self, dir: Option<u32>) -> Result<Vec<u8>, Error> {
        match (dir, &self.root) {
            (None, Root::Fixed { sector, count }) => {
                let scale = self.bps / SECTOR as u64;
                let mut b = vec![0u8; (*count * self.bps) as usize];
                let at = self.start + *sector * scale;
                self.disk.read(at, &mut b)?;
                Ok(b)
            }
            (None, Root::Cluster(c)) => {
                let c = *c;
                self.read_chain(c, usize::MAX)
            }
            (Some(c), _) => self.read_chain(c, usize::MAX),
        }
    }

    fn read_chain(&mut self, first: u32, max: usize) -> Result<Vec<u8>, Error> {
        let cb = self.cluster_bytes();
        let mut out = Vec::new();
        let mut buf = vec![0u8; cb];
        for c in self.chain(first) {
            if out.len() >= max {
                break;
            }
            self.read_cluster(c, &mut buf)?;
            out.extend_from_slice(&buf);
        }
        Ok(out)
    }

    fn parse_dir(bytes: &[u8], prefix: &str) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut lfn: Vec<(u8, [u16; 13])> = Vec::new();
        let mut lfn_sum = 0u8;
        for e in bytes.chunks_exact(32) {
            match e[0] {
                0x00 => break,
                0xE5 => {
                    lfn.clear();
                    continue;
                }
                _ => {}
            }
            let attr = e[11];
            if attr & 0x3F == 0x0F {
                let mut part = [0u16; 13];
                let idx = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                for (k, &o) in idx.iter().enumerate() {
                    part[k] = le16(e, o);
                }
                if e[0] & 0x40 != 0 {
                    lfn.clear();
                    lfn_sum = e[13];
                }
                lfn.push((e[0] & 0x1F, part));
                continue;
            }
            if attr & 0x08 != 0 {
                lfn.clear();
                continue; // volume label
            }
            let short = short_name(&e[0..11], e[12]);
            let long = if !lfn.is_empty() && lfn_sum == lfn_checksum(&e[0..11]) {
                lfn.sort_by_key(|(ord, _)| *ord);
                let units: Vec<u16> =
                    lfn.iter().flat_map(|(_, p)| p.iter().copied()).take_while(|&u| u != 0 && u != 0xFFFF).collect();
                Some(String::from_utf16_lossy(&units))
            } else {
                None
            };
            lfn.clear();
            let name = long.unwrap_or(short);
            if name == "." || name == ".." {
                continue;
            }
            let date = le16(e, 24);
            let time = le16(e, 22);
            let modified = (date != 0).then(|| {
                (
                    1980 + (date >> 9),
                    ((date >> 5) & 0xF) as u8,
                    (date & 0x1F) as u8,
                    (time >> 11) as u8,
                    ((time >> 5) & 0x3F) as u8,
                    ((time & 0x1F) * 2) as u8,
                )
            });
            let path = if prefix.is_empty() { name.clone() } else { alloc::format!("{prefix}/{name}") };
            out.push(Entry {
                path,
                name,
                is_dir: attr & 0x10 != 0,
                size: le32(e, 28),
                cluster: (le16(e, 20) as u32) << 16 | le16(e, 26) as u32,
                modified,
            });
        }
        out
    }

    /// Every file and directory on the volume (depth-first).
    pub fn walk(&mut self) -> Result<Vec<Entry>, Error> {
        let mut out = Vec::new();
        let mut stack: Vec<(Option<u32>, String, usize)> = vec![(None, String::new(), 0)];
        while let Some((dir, prefix, depth)) = stack.pop() {
            let bytes = self.dir_bytes(dir)?;
            for e in Self::parse_dir(&bytes, &prefix) {
                if e.is_dir && depth < 32 && e.cluster >= 2 {
                    stack.push((Some(e.cluster), e.path.clone(), depth + 1));
                }
                out.push(e);
            }
            if out.len() > 1_000_000 {
                return Err(Error::TooLarge);
            }
        }
        Ok(out)
    }

    /// Reads a file's contents (at most `max` bytes).
    pub fn read(&mut self, e: &Entry, max: usize) -> Result<Vec<u8>, Error> {
        if e.is_dir {
            return Err(Error::Corrupt);
        }
        let want = (e.size as usize).min(max);
        let mut data = self.read_chain(e.cluster, want)?;
        if data.len() < want {
            return Err(Error::Corrupt);
        }
        data.truncate(want);
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::process::Command;
    use std::string::ToString;

    struct FileDisk(std::vec::Vec<u8>);

    impl Disk for FileDisk {
        fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
            let at = sector as usize * SECTOR;
            buf.copy_from_slice(self.0.get(at..at + buf.len()).ok_or(Error::Io)?);
            Ok(())
        }
    }

    fn tools() -> bool {
        Command::new("mkfs.fat").arg("--help").output().is_ok() && Command::new("mcopy").arg("-V").output().is_ok()
    }

    /// Builds an image with the host's mkfs.fat/mcopy (independent oracle).
    fn image(bits: &str, size_kib: u32, files: &[(&str, std::vec::Vec<u8>)]) -> std::vec::Vec<u8> {
        let dir = std::env::temp_dir().join(std::format!("atrium-fat-test-{bits}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("disk.img");
        let st = Command::new("mkfs.fat")
            .args(["-C", "-F", bits, "-n", "ATRIUMTEST"])
            .arg(&img)
            .arg(size_kib.to_string())
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", std::string::String::from_utf8_lossy(&st.stderr));
        for (path, data) in files {
            let src = dir.join("src").join(path);
            std::fs::create_dir_all(src.parent().unwrap()).unwrap();
            std::fs::write(&src, data).unwrap();
        }
        let st = Command::new("mcopy")
            .args(["-s", "-i"])
            .arg(&img)
            .args(std::fs::read_dir(dir.join("src")).unwrap().map(|e| e.unwrap().path()))
            .arg("::/")
            .env("MTOOLS_SKIP_CHECK", "1")
            .env("LC_ALL", "C.UTF-8")
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", std::string::String::from_utf8_lossy(&st.stderr));
        let bytes = std::fs::read(&img).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        bytes
    }

    fn corpus() -> std::vec::Vec<(&'static str, std::vec::Vec<u8>)> {
        std::vec![
            ("readme.txt", b"hello from a FAT volume\n".to_vec()),
            ("Receipts 2026/July/Café Lisbon receipt with a long name.txt", b"Total: 12.40 EUR\n".to_vec()),
            ("Receipts 2026/July/UPPER.TXT", b"x".repeat(5000)),
            ("photos/beach/IMG_0001.jpg", (0..70_000u32).map(|i| (i * 31 % 251) as u8).collect()),
            ("empty.dat", std::vec::Vec::new()),
        ]
    }

    #[test]
    fn reads_fat12_fat16_fat32_images() {
        if !tools() {
            std::println!("skipping: mkfs.fat/mcopy not installed");
            return;
        }
        for (bits, kib) in [("12", 2048), ("16", 32 * 1024), ("32", 64 * 1024)] {
            let files = corpus();
            let mut v = Volume::open(FileDisk(image(bits, kib, &files))).unwrap();
            let expect = match bits {
                "12" => FatType::Fat12,
                "16" => FatType::Fat16,
                _ => FatType::Fat32,
            };
            assert_eq!(v.fat_type(), expect, "FAT{bits}");
            assert_eq!(v.label, "ATRIUMTEST");
            let entries = v.walk().unwrap();
            for (path, data) in &files {
                let e = entries.iter().find(|e| e.path == *path).unwrap_or_else(|| {
                    panic!("FAT{bits}: {path} missing from {:?}", entries.iter().map(|e| &e.path).collect::<std::vec::Vec<_>>())
                });
                assert_eq!(e.size as usize, data.len());
                assert_eq!(&v.read(e, usize::MAX).unwrap(), data, "FAT{bits}: {path} content");
                assert!(e.modified_iso().unwrap().starts_with("20"));
            }
            assert!(entries.iter().any(|e| e.is_dir && e.path == "Receipts 2026/July"));
        }
    }

    #[test]
    fn rejects_non_fat() {
        assert_eq!(Volume::open(FileDisk(std::vec![0u8; 64 * 1024])).err(), Some(Error::NotFat));
    }
}
