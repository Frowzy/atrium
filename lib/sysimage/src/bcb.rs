//! The boot control block: one sector in the "atrium-boot" partition that
//! says which slot to boot, how many tries a new one has left, and which
//! slots have been confirmed good by a running system. Ignition decrements
//! the tries before booting an unconfirmed slot; the system marks itself
//! good once it is up; a slot that runs out of tries is abandoned for the
//! other one. (Android's A/B "misc" block works the same way.)

pub const MAGIC: [u8; 8] = *b"ATRBOOT1";
pub const SECTOR: usize = 512;
/// Boots a new image gets before it is given up on.
pub const TRIES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bcb {
    pub active: u8,
    pub tries: [u8; 2],
    pub good: [bool; 2],
    /// Counts every write, for the log.
    pub generation: u32,
}

impl Bcb {
    /// A fresh install: slot A is known good.
    pub fn fresh() -> Bcb {
        Bcb { active: 0, tries: [0, 0], good: [true, false], generation: 0 }
    }

    pub fn decode(s: &[u8]) -> Option<Bcb> {
        if s.len() < SECTOR || s[0..8] != MAGIC {
            return None;
        }
        let sum = u32::from_le_bytes(s[508..512].try_into().unwrap());
        if crate::crc32::crc32(&s[..508]) != sum || s[8] > 1 {
            return None;
        }
        Some(Bcb { active: s[8], tries: [s[9], s[10]], good: [s[11] != 0, s[12] != 0], generation: u32::from_le_bytes(s[16..20].try_into().unwrap()) })
    }

    pub fn encode(&self) -> [u8; SECTOR] {
        let mut s = [0u8; SECTOR];
        s[0..8].copy_from_slice(&MAGIC);
        s[8] = self.active;
        s[9] = self.tries[0];
        s[10] = self.tries[1];
        s[11] = self.good[0] as u8;
        s[12] = self.good[1] as u8;
        s[16..20].copy_from_slice(&self.generation.to_le_bytes());
        let sum = crate::crc32::crc32(&s[..508]);
        s[508..512].copy_from_slice(&sum.to_le_bytes());
        s
    }

    fn usable(&self, slot: u8) -> bool {
        self.good[slot as usize] || self.tries[slot as usize] > 0
    }

    /// Which slot to boot, and the block to write before booting it.
    /// None if neither slot can be booted.
    pub fn choose(&self) -> Option<(u8, Bcb)> {
        let mut b = *self;
        if !b.usable(b.active) {
            let other = 1 - b.active;
            if !b.usable(other) {
                return None;
            }
            b.active = other;
        }
        let s = b.active as usize;
        if !b.good[s] {
            b.tries[s] -= 1;
        }
        b.generation = b.generation.wrapping_add(1);
        Some((b.active, b))
    }

    /// The image in `slot` failed its checks: never try it again.
    pub fn mark_bad(&self, slot: u8) -> Bcb {
        let mut b = *self;
        b.tries[slot as usize] = 0;
        b.good[slot as usize] = false;
        b.generation = b.generation.wrapping_add(1);
        b
    }

    /// The running system came up: its slot is good from now on.
    pub fn mark_good(&self) -> Bcb {
        let mut b = *self;
        b.good[b.active as usize] = true;
        b.tries[b.active as usize] = 0;
        b.generation = b.generation.wrapping_add(1);
        b
    }

    /// A new image was written into `slot`: boot it next, with a few tries.
    pub fn install(&self, slot: u8) -> Bcb {
        let mut b = *self;
        b.active = slot;
        b.tries[slot as usize] = TRIES;
        b.good[slot as usize] = false;
        b.generation = b.generation.wrapping_add(1);
        b
    }
}
