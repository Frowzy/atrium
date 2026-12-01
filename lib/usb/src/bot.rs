//! USB Mass Storage Bulk-Only Transport (BOT 1.0) carrying SCSI commands
//! (SPC-4 / SBC-3): each command is a 31-byte CBW out, an optional data
//! phase, and a 13-byte CSW back.

pub const CBW_LEN: usize = 31;
pub const CSW_LEN: usize = 13;
const CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC"
const CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS"

pub const SUBCLASS_SCSI: u8 = 6;
pub const PROTOCOL_BULK_ONLY: u8 = 0x50;

/// A SCSI command descriptor block, up to 16 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub cdb: [u8; 16],
    pub len: u8,
    /// Bytes in the data phase, and its direction.
    pub data: u32,
    pub data_in: bool,
}

impl Command {
    fn new(bytes: &[u8], data: u32, data_in: bool) -> Command {
        let mut cdb = [0u8; 16];
        cdb[..bytes.len()].copy_from_slice(bytes);
        Command { cdb, len: bytes.len() as u8, data, data_in }
    }
    pub fn test_unit_ready() -> Command {
        Command::new(&[0x00, 0, 0, 0, 0, 0], 0, false)
    }
    pub fn request_sense() -> Command {
        Command::new(&[0x03, 0, 0, 0, 18, 0], 18, true)
    }
    pub fn inquiry() -> Command {
        Command::new(&[0x12, 0, 0, 0, 36, 0], 36, true)
    }
    pub fn read_capacity() -> Command {
        Command::new(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8, true)
    }
    pub fn read10(lba: u32, blocks: u16, block_size: u32) -> Command {
        let l = lba.to_be_bytes();
        let n = blocks.to_be_bytes();
        Command::new(&[0x28, 0, l[0], l[1], l[2], l[3], 0, n[0], n[1], 0], blocks as u32 * block_size, true)
    }
    pub fn write10(lba: u32, blocks: u16, block_size: u32) -> Command {
        let l = lba.to_be_bytes();
        let n = blocks.to_be_bytes();
        Command::new(&[0x2A, 0, l[0], l[1], l[2], l[3], 0, n[0], n[1], 0], blocks as u32 * block_size, false)
    }
    pub fn synchronize_cache() -> Command {
        Command::new(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0, false)
    }

    /// The Command Block Wrapper for this command.
    pub fn cbw(&self, tag: u32, lun: u8) -> [u8; CBW_LEN] {
        let mut b = [0u8; CBW_LEN];
        b[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        b[4..8].copy_from_slice(&tag.to_le_bytes());
        b[8..12].copy_from_slice(&self.data.to_le_bytes());
        b[12] = if self.data_in { 0x80 } else { 0 };
        b[13] = lun & 0x0F;
        b[14] = self.len;
        b[15..15 + self.len as usize].copy_from_slice(&self.cdb[..self.len as usize]);
        b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed,
    PhaseError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Csw {
    pub tag: u32,
    pub residue: u32,
    pub status: Status,
}

/// Parses a Command Status Wrapper; None if it isn't a valid one.
pub fn csw(b: &[u8]) -> Option<Csw> {
    if b.len() < CSW_LEN || u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != CSW_SIGNATURE {
        return None;
    }
    let status = match b[12] {
        0 => Status::Passed,
        1 => Status::Failed,
        _ => Status::PhaseError,
    };
    Some(Csw { tag: u32::from_le_bytes([b[4], b[5], b[6], b[7]]), residue: u32::from_le_bytes([b[8], b[9], b[10], b[11]]), status })
}

/// READ CAPACITY (10) data: (number of blocks, block size).
pub fn capacity(b: &[u8]) -> Option<(u64, u32)> {
    if b.len() < 8 {
        return None;
    }
    let last = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
    Some((last + 1, u32::from_be_bytes([b[4], b[5], b[6], b[7]])))
}

/// INQUIRY data: (vendor, product), trimmed.
pub fn inquiry(b: &[u8]) -> Option<(alloc::string::String, alloc::string::String)> {
    if b.len() < 32 {
        return None;
    }
    let text = |r: &[u8]| alloc::string::String::from_utf8_lossy(r).trim().into();
    Some((text(&b[8..16]), text(&b[16..32])))
}

/// REQUEST SENSE (fixed format): (sense key, additional sense code, qualifier).
pub fn sense(b: &[u8]) -> Option<(u8, u8, u8)> {
    if b.len() < 14 || b[0] & 0x7E != 0x70 {
        return None;
    }
    Some((b[2] & 0x0F, b[12], b[13]))
}
