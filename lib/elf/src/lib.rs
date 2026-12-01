//! A small, bounds-checked ELF64 reader for x86-64 executables, written from
//! the System V ABI / ELF-64 object file format specification. Used by
//! Ignition to load Keel and by Keel to load user-space servers.
#![no_std]

pub const PT_LOAD: u32 = 1;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PHDR_SIZE: usize = 56;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    NotExecutable,
    NotX86_64,
    BadProgramHeaders,
    SegmentOutOfBounds,
}

#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

impl Segment {
    pub fn is_load(&self) -> bool {
        self.kind == PT_LOAD
    }
    pub fn readable(&self) -> bool {
        self.flags & PF_R != 0
    }
    pub fn writable(&self) -> bool {
        self.flags & PF_W != 0
    }
    pub fn executable(&self) -> bool {
        self.flags & PF_X != 0
    }
}

pub struct Elf<'a> {
    data: &'a [u8],
    entry: u64,
    phoff: usize,
    phentsize: usize,
    phnum: usize,
}

fn u16_at(d: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(off..off + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(off..off + 4)?.try_into().ok()?))
}
fn u64_at(d: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(d.get(off..off + 8)?.try_into().ok()?))
}

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, ElfError> {
        if data.len() < 64 {
            return Err(ElfError::TooSmall);
        }
        if data[0..4] != [0x7f, b'E', b'L', b'F'] {
            return Err(ElfError::BadMagic);
        }
        if data[4] != 2 {
            return Err(ElfError::NotElf64);
        }
        if data[5] != 1 {
            return Err(ElfError::NotLittleEndian);
        }
        if u16_at(data, 16) != Some(ET_EXEC) {
            return Err(ElfError::NotExecutable);
        }
        if u16_at(data, 18) != Some(EM_X86_64) {
            return Err(ElfError::NotX86_64);
        }
        let entry = u64_at(data, 24).ok_or(ElfError::TooSmall)?;
        let phoff = u64_at(data, 32).ok_or(ElfError::TooSmall)? as usize;
        let phentsize = u16_at(data, 54).ok_or(ElfError::TooSmall)? as usize;
        let phnum = u16_at(data, 56).ok_or(ElfError::TooSmall)? as usize;
        if phentsize < PHDR_SIZE {
            return Err(ElfError::BadProgramHeaders);
        }
        let table_end = phnum
            .checked_mul(phentsize)
            .and_then(|n| n.checked_add(phoff))
            .ok_or(ElfError::BadProgramHeaders)?;
        if table_end > data.len() {
            return Err(ElfError::BadProgramHeaders);
        }
        let elf = Elf { data, entry, phoff, phentsize, phnum };
        for seg in elf.segments() {
            if seg.is_load() {
                elf.segment_data(&seg)?;
                if seg.memsz < seg.filesz {
                    return Err(ElfError::SegmentOutOfBounds);
                }
            }
        }
        Ok(elf)
    }

    pub fn entry(&self) -> u64 {
        self.entry
    }

    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        (0..self.phnum).filter_map(move |i| {
            let b = self.phoff + i * self.phentsize;
            let d = self.data;
            Some(Segment {
                kind: u32_at(d, b)?,
                flags: u32_at(d, b + 4)?,
                offset: u64_at(d, b + 8)?,
                vaddr: u64_at(d, b + 16)?,
                filesz: u64_at(d, b + 32)?,
                memsz: u64_at(d, b + 40)?,
                align: u64_at(d, b + 48)?,
            })
        })
    }

    pub fn load_segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.segments().filter(|s| s.is_load() && s.memsz > 0)
    }

    /// The file bytes of a segment (length `filesz`).
    pub fn segment_data(&self, seg: &Segment) -> Result<&'a [u8], ElfError> {
        let start = usize::try_from(seg.offset).map_err(|_| ElfError::SegmentOutOfBounds)?;
        let len = usize::try_from(seg.filesz).map_err(|_| ElfError::SegmentOutOfBounds)?;
        let end = start.checked_add(len).ok_or(ElfError::SegmentOutOfBounds)?;
        self.data.get(start..end).ok_or(ElfError::SegmentOutOfBounds)
    }

    /// Lowest and highest (exclusive) virtual address of all loadable segments.
    pub fn load_span(&self) -> Option<(u64, u64)> {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        for s in self.load_segments() {
            lo = lo.min(s.vaddr);
            hi = hi.max(s.vaddr.checked_add(s.memsz)?);
        }
        if lo < hi { Some((lo, hi)) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_garbage() {
        assert_eq!(Elf::parse(&[0u8; 10]).err(), Some(ElfError::TooSmall));
        assert_eq!(Elf::parse(&[0u8; 64]).err(), Some(ElfError::BadMagic));
    }

    #[test]
    fn rejects_truncated_program_headers() {
        let mut h = [0u8; 64];
        h[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        h[4] = 2;
        h[5] = 1;
        h[16..18].copy_from_slice(&2u16.to_le_bytes());
        h[18..20].copy_from_slice(&62u16.to_le_bytes());
        h[32..40].copy_from_slice(&64u64.to_le_bytes());
        h[54..56].copy_from_slice(&56u16.to_le_bytes());
        h[56..58].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(Elf::parse(&h).err(), Some(ElfError::BadProgramHeaders));
    }
}
