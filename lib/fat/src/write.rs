//! Writing files (export): allocate clusters, write data, link the FAT (all
//! copies), and add directory entries with VFAT long names, creating
//! directories on the way. Checked against mkfs.fat, mtools and fsck.fat.

use crate::{DiskMut, Error, FatType, Root, SECTOR, Volume, lfn_checksum};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// (year, month, day, hour, minute, second)
pub type Stamp = (u16, u8, u8, u8, u8, u8);

fn fat_date((y, mo, d, ..): Stamp) -> u16 {
    ((y.saturating_sub(1980) & 0x7F) << 9) | ((mo as u16) << 5) | d as u16
}

fn fat_time((_, _, _, h, mi, s): Stamp) -> u16 {
    ((h as u16) << 11) | ((mi as u16) << 5) | (s as u16 / 2)
}

/// Characters allowed in an 8.3 short name (besides letters and digits).
fn short_ok(c: char) -> bool {
    c.is_ascii_alphanumeric() || "$%'-_@~`!(){}^#&".contains(c)
}

impl<D: DiskMut> Volume<D> {
    fn set_fat(&mut self, n: u32, v: u32) {
        let n = n as usize;
        match self.fat_type {
            FatType::Fat12 => {
                let o = n + n / 2;
                let w = u16::from_le_bytes([self.fat[o], self.fat[o + 1]]);
                let w = if n % 2 == 1 { (w & 0x000F) | ((v as u16 & 0xFFF) << 4) } else { (w & 0xF000) | (v as u16 & 0xFFF) };
                self.fat[o..o + 2].copy_from_slice(&w.to_le_bytes());
            }
            FatType::Fat16 => self.fat[2 * n..2 * n + 2].copy_from_slice(&(v as u16).to_le_bytes()),
            FatType::Fat32 => {
                let old = u32::from_le_bytes(self.fat[4 * n..4 * n + 4].try_into().unwrap());
                let v = (old & 0xF000_0000) | (v & 0x0FFF_FFFF);
                self.fat[4 * n..4 * n + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }

    fn is_free(&self, n: u32) -> bool {
        let n = n as usize;
        match self.fat_type {
            FatType::Fat12 => {
                let o = n + n / 2;
                let w = u16::from_le_bytes([self.fat[o], self.fat[o + 1]]);
                (if n % 2 == 1 { w >> 4 } else { w & 0xFFF }) == 0
            }
            FatType::Fat16 => u16::from_le_bytes([self.fat[2 * n], self.fat[2 * n + 1]]) == 0,
            FatType::Fat32 => u32::from_le_bytes(self.fat[4 * n..4 * n + 4].try_into().unwrap()) & 0x0FFF_FFFF == 0,
        }
    }

    fn eoc(&self) -> u32 {
        match self.fat_type {
            FatType::Fat12 => 0xFFF,
            FatType::Fat16 => 0xFFFF,
            FatType::Fat32 => 0x0FFF_FFFF,
        }
    }

    /// Allocates `n` clusters as a chain; returns them in order.
    fn alloc(&mut self, n: usize) -> Result<Vec<u32>, Error> {
        let mut got = Vec::with_capacity(n);
        let mut c = 2;
        while got.len() < n && c < self.clusters + 2 {
            if self.is_free(c) {
                got.push(c);
            }
            c += 1;
        }
        if got.len() < n {
            return Err(Error::Full);
        }
        for w in got.windows(2) {
            self.set_fat(w[0], w[1]);
        }
        if let Some(&last) = got.last() {
            let eoc = self.eoc();
            self.set_fat(last, eoc);
        }
        Ok(got)
    }

    /// Writes the in-memory FAT to every copy, and marks FAT32's free count unknown.
    fn flush_fat(&mut self) -> Result<(), Error> {
        let scale = self.bps / SECTOR as u64;
        for i in 0..self.nfats {
            let at = self.start + (self.fat_start + i * self.fat_size) * scale;
            let fat = core::mem::take(&mut self.fat);
            let r = self.disk.write(at, &fat);
            self.fat = fat;
            r?;
        }
        if let Some(s) = self.fsinfo {
            let at = self.start + s * scale;
            let mut b = [0u8; SECTOR];
            self.disk.read(at, &mut b)?;
            if b[0..4] == *b"RRaA" {
                b[488..496].copy_from_slice(&[0xFF; 8]);
                self.disk.write(at, &b)?;
            }
        }
        self.disk.flush()
    }

    fn write_cluster(&mut self, c: u32, data: &[u8]) -> Result<(), Error> {
        let sector = self.first_data + (c as u64 - 2) * self.spc;
        let scale = self.bps / SECTOR as u64;
        let mut buf = vec![0u8; self.cluster_bytes()];
        buf[..data.len()].copy_from_slice(data);
        self.disk.write(self.start + sector * scale, &buf)
    }

    /// Writes a directory's bytes back (the root region or its cluster chain).
    fn write_dir(&mut self, dir: Option<u32>, bytes: &[u8]) -> Result<(), Error> {
        match (dir, &self.root) {
            (None, Root::Fixed { sector, .. }) => {
                let scale = self.bps / SECTOR as u64;
                let at = self.start + *sector * scale;
                self.disk.write(at, bytes)
            }
            (None, Root::Cluster(c)) => {
                let c = *c;
                self.write_chain(c, bytes)
            }
            (Some(c), _) => self.write_chain(c, bytes),
        }
    }

    fn write_chain(&mut self, first: u32, bytes: &[u8]) -> Result<(), Error> {
        let cb = self.cluster_bytes();
        for (c, part) in self.chain(first).into_iter().zip(bytes.chunks(cb)) {
            self.write_cluster(c, part)?;
        }
        Ok(())
    }

    /// Finds a directory entry by name (long or short, case-insensitive).
    fn lookup(&mut self, dir: Option<u32>, name: &str) -> Result<Option<crate::Entry>, Error> {
        let bytes = self.dir_bytes(dir)?;
        Ok(Self::parse_dir(&bytes, "").into_iter().find(|e| e.name.eq_ignore_ascii_case(name)))
    }

    /// The short names already used in a directory.
    fn short_names(bytes: &[u8]) -> Vec<[u8; 11]> {
        bytes
            .chunks_exact(32)
            .take_while(|e| e[0] != 0)
            .filter(|e| e[0] != 0xE5 && e[11] & 0x3F != 0x0F)
            .map(|e| e[0..11].try_into().unwrap())
            .collect()
    }

    /// An 8.3 name for `name`, unique among `used`; and whether a long name is needed.
    fn short_name_for(name: &str, used: &[[u8; 11]]) -> ([u8; 11], bool) {
        let (base, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
            _ => (name, ""),
        };
        let clean = |s: &str, n: usize| -> String { s.chars().filter(|c| *c != ' ' && *c != '.').map(|c| c.to_ascii_uppercase()).filter(|c| short_ok(*c)).take(n).collect() };
        let (b, e) = (clean(base, 8), clean(ext, 3));
        let exact = b.len() == base.len() && e.len() == ext.len() && base.chars().all(|c| short_ok(c) && !c.is_ascii_lowercase()) && ext.chars().all(|c| short_ok(c) && !c.is_ascii_lowercase());
        let pack = |b: &str| {
            let mut out = [b' '; 11];
            out[..b.len()].copy_from_slice(b.as_bytes());
            out[8..8 + e.len()].copy_from_slice(e.as_bytes());
            out
        };
        if exact && !b.is_empty() && !used.contains(&pack(&b)) {
            return (pack(&b), false);
        }
        let stem: String = if b.is_empty() { String::from("FILE") } else { b };
        for n in 1..1_000_000u32 {
            let tail = alloc::format!("~{n}");
            let keep = 8 - tail.len();
            let cand = alloc::format!("{}{tail}", &stem[..stem.len().min(keep)]);
            let packed = pack(&cand);
            if !used.contains(&packed) {
                return (packed, true);
            }
        }
        (pack(&stem), true)
    }

    /// Adds an entry (with long-name entries if needed) to a directory.
    fn add_entry(&mut self, dir: Option<u32>, name: &str, attr: u8, cluster: u32, size: u32, when: Stamp) -> Result<(), Error> {
        let mut bytes = self.dir_bytes(dir)?;
        let (short, needs_lfn) = Self::short_name_for(name, &Self::short_names(&bytes));
        let units: Vec<u16> = name.encode_utf16().collect();
        let lfn_count = if needs_lfn { units.len().div_ceil(13) } else { 0 };
        let need = lfn_count + 1;
        // A run of `need` free slots (deleted or never used).
        let find = |b: &[u8]| -> Option<usize> {
            let mut run = 0;
            for (i, e) in b.chunks_exact(32).enumerate() {
                if e[0] == 0 || e[0] == 0xE5 {
                    run += 1;
                    if run == need {
                        return Some(i + 1 - need);
                    }
                } else {
                    run = 0;
                }
            }
            None
        };
        let slot = match find(&bytes) {
            Some(s) => s,
            None => {
                // Grow a cluster directory by one zeroed cluster.
                let first = match (dir, &self.root) {
                    (Some(c), _) => c,
                    (None, Root::Cluster(c)) => *c,
                    (None, Root::Fixed { .. }) => return Err(Error::Full),
                };
                let last = *self.chain(first).last().ok_or(Error::Corrupt)?;
                let new = self.alloc(1)?[0];
                self.set_fat(last, new);
                self.write_cluster(new, &[])?;
                bytes.extend(vec![0u8; self.cluster_bytes()]);
                find(&bytes).ok_or(Error::Full)?
            }
        };
        let sum = lfn_checksum(&short);
        for k in 0..lfn_count {
            // Long-name entries are stored last part first.
            let part = lfn_count - k;
            let mut e = [0u8; 32];
            e[0] = part as u8 | if k == 0 { 0x40 } else { 0 };
            e[11] = 0x0F;
            e[13] = sum;
            let idx = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
            for (j, &o) in idx.iter().enumerate() {
                let at = (part - 1) * 13 + j;
                let u = match at.cmp(&units.len()) {
                    core::cmp::Ordering::Less => units[at],
                    core::cmp::Ordering::Equal => 0x0000,
                    core::cmp::Ordering::Greater => 0xFFFF,
                };
                e[o..o + 2].copy_from_slice(&u.to_le_bytes());
            }
            bytes[(slot + k) * 32..(slot + k + 1) * 32].copy_from_slice(&e);
        }
        let mut e = [0u8; 32];
        e[0..11].copy_from_slice(&short);
        e[11] = attr;
        let (t, d) = (fat_time(when), fat_date(when));
        e[14..16].copy_from_slice(&t.to_le_bytes());
        e[16..18].copy_from_slice(&d.to_le_bytes());
        e[18..20].copy_from_slice(&d.to_le_bytes());
        e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        e[22..24].copy_from_slice(&t.to_le_bytes());
        e[24..26].copy_from_slice(&d.to_le_bytes());
        e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        bytes[(slot + lfn_count) * 32..(slot + need) * 32].copy_from_slice(&e);
        self.write_dir(dir, &bytes)
    }

    /// The directory at `path` ("a/b"), created (with parents) if missing.
    fn make_dirs(&mut self, path: &[&str], when: Stamp) -> Result<Option<u32>, Error> {
        let mut dir: Option<u32> = None;
        for part in path {
            dir = match self.lookup(dir, part)? {
                Some(e) if e.is_dir => Some(e.cluster),
                Some(_) => return Err(Error::Corrupt),
                None => {
                    let c = self.alloc(1)?[0];
                    // "." and "..": the parent is 0 when it is the root.
                    let parent = dir.unwrap_or(0);
                    let mut b = vec![0u8; self.cluster_bytes()];
                    for (i, (n, cl)) in [(*b".          ", c), (*b"..         ", parent)].iter().enumerate() {
                        let e = &mut b[i * 32..(i + 1) * 32];
                        e[0..11].copy_from_slice(n);
                        e[11] = 0x10;
                        e[20..22].copy_from_slice(&((cl >> 16) as u16).to_le_bytes());
                        e[26..28].copy_from_slice(&(*cl as u16).to_le_bytes());
                        e[22..24].copy_from_slice(&fat_time(when).to_le_bytes());
                        e[24..26].copy_from_slice(&fat_date(when).to_le_bytes());
                    }
                    self.write_cluster(c, &b)?;
                    self.add_entry(dir, part, 0x10, c, 0, when)?;
                    Some(c)
                }
            };
        }
        Ok(dir)
    }

    /// Creates a file at `path` ("dir/sub/name.ext"), making directories as
    /// needed. If the name is taken, " (2)", " (3)"… is added before the
    /// extension. Returns the path actually written.
    pub fn create(&mut self, path: &str, data: &[u8], when: Stamp) -> Result<String, Error> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let (name, dirs) = parts.split_last().ok_or(Error::Corrupt)?;
        let dir = self.make_dirs(dirs, when)?;
        let mut name = String::from(*name);
        if self.lookup(dir, &name)?.is_some() {
            let (stem, ext) = match name.rfind('.') {
                Some(i) if i > 0 => (String::from(&name[..i]), String::from(&name[i..])),
                _ => (name.clone(), String::new()),
            };
            for n in 2.. {
                let cand = alloc::format!("{stem} ({n}){ext}");
                if self.lookup(dir, &cand)?.is_none() {
                    name = cand;
                    break;
                }
            }
        }
        let cb = self.cluster_bytes();
        let clusters = if data.is_empty() { Vec::new() } else { self.alloc(data.len().div_ceil(cb))? };
        for (c, part) in clusters.iter().zip(data.chunks(cb)) {
            self.write_cluster(*c, part)?;
        }
        self.add_entry(dir, &name, 0x20, clusters.first().copied().unwrap_or(0), data.len() as u32, when)?;
        self.flush_fat()?;
        let mut out: Vec<&str> = dirs.to_vec();
        out.push(&name);
        Ok(out.join("/"))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::process::Command;
    use std::string::ToString;

    struct FileDisk(std::vec::Vec<u8>);
    impl crate::Disk for FileDisk {
        fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
            let at = sector as usize * SECTOR;
            buf.copy_from_slice(self.0.get(at..at + buf.len()).ok_or(Error::Io)?);
            Ok(())
        }
    }
    impl DiskMut for FileDisk {
        fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
            let at = sector as usize * SECTOR;
            self.0.get_mut(at..at + buf.len()).ok_or(Error::Io)?.copy_from_slice(buf);
            Ok(())
        }
    }

    fn have_tools() -> bool {
        ["mkfs.fat", "fsck.fat", "mcopy"].iter().all(|t| Command::new(t).arg("--help").output().is_ok())
    }

    #[test]
    fn written_files_pass_fsck_and_read_back_with_mtools() {
        if !have_tools() {
            std::eprintln!("skipping: mkfs.fat/fsck.fat/mtools not installed");
            return;
        }
        for (bits, kib) in [("12", 1024u32), ("16", 16 * 1024), ("32", 40 * 1024)] {
            let dir = std::env::temp_dir().join(std::format!("atrium-fatw-{bits}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let img = dir.join("disk.img");
            let st = Command::new("mkfs.fat").args(["-C", "-F", bits, "-n", "EXPORT"]).arg(&img).arg(kib.to_string()).output().unwrap();
            assert!(st.status.success());
            let mut v = Volume::open(FileDisk(std::fs::read(&img).unwrap())).unwrap();
            let when = (2026, 7, 14, 12, 30, 10);
            let big: std::vec::Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
            let mut written = std::vec::Vec::new();
            written.push(v.create("README.TXT", b"short name", when).unwrap());
            written.push(v.create("Atrium export/Receipts/2025/03/2025-03-04 Café Lisboa 12.txt", b"Total: 12.40 EUR\n", when).unwrap());
            written.push(v.create("Atrium export/Receipts/2025/03/2025-03-04 Café Lisboa 12.txt", b"again", when).unwrap());
            written.push(v.create("Atrium export/big.bin", &big, when).unwrap());
            written.push(v.create("Atrium export/empty.txt", b"", when).unwrap());
            // Enough entries to grow a directory past one cluster.
            for i in 0..70 {
                v.create(&std::format!("Atrium export/many/A rather long file name number {i}.txt"), std::format!("{i}").as_bytes(), when).unwrap();
            }
            assert_eq!(written[2], "Atrium export/Receipts/2025/03/2025-03-04 Café Lisboa 12 (2).txt");
            std::fs::write(&img, &v.disk.0).unwrap();
            // fsck.fat must find nothing to fix.
            let fsck = Command::new("fsck.fat").args(["-n", "-v"]).arg(&img).output().unwrap();
            let report = std::string::String::from_utf8_lossy(&fsck.stdout).to_string() + &std::string::String::from_utf8_lossy(&fsck.stderr);
            assert!(fsck.status.success(), "FAT{bits}: fsck.fat failed:\n{report}");
            // mtools reads the files back byte for byte.
            let out = dir.join("out");
            let st = Command::new("mcopy").args(["-s", "-n", "-i"]).arg(&img).arg("::/Atrium export").arg(&out).env("MTOOLS_SKIP_CHECK", "1").env("LC_ALL", "C.UTF-8").output().unwrap();
            assert!(st.status.success(), "{}", std::string::String::from_utf8_lossy(&st.stderr));
            assert_eq!(std::fs::read(out.join("Receipts/2025/03/2025-03-04 Café Lisboa 12.txt")).unwrap(), b"Total: 12.40 EUR\n");
            assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), big);
            assert_eq!(std::fs::read(out.join("many/A rather long file name number 69.txt")).unwrap(), b"69");
            assert_eq!(std::fs::read_dir(out.join("many")).unwrap().count(), 70);
            // And so does our own reader, timestamps included.
            let mut r = Volume::open(FileDisk(std::fs::read(&img).unwrap())).unwrap();
            let all = r.walk().unwrap();
            let e = all.iter().find(|e| e.path == "Atrium export/Receipts/2025/03/2025-03-04 Café Lisboa 12 (2).txt").unwrap();
            assert_eq!(r.read(e, usize::MAX).unwrap(), b"again");
            assert_eq!(e.modified, Some((2026, 7, 14, 12, 30, 10)));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
