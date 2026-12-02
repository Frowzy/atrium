//! Advanced receive and transmit descriptors (82576 datasheet §7.1.5,
//! §7.2.2.3; the same layout on I210 and I225), and the models we drive.

/// Bytes per receive buffer (SRRCTL.BSIZEPACKET is in KiB).
pub const BUFFER: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// 82576: what QEMU emulates.
    I82576,
    I210,
    I225,
}

/// (name, family, checked against an emulator) for a PCI device ID.
pub fn model(device: u16) -> Option<(&'static str, Family, bool)> {
    Some(match device {
        0x10C9 | 0x10E6 | 0x10E7 | 0x10E8 | 0x1526 | 0x150A | 0x1518 | 0x150D => ("82576", Family::I82576, true),
        0x1533 | 0x1536 | 0x1537 | 0x1538 | 0x157B | 0x157C => ("I210", Family::I210, false),
        0x1539 => ("I211", Family::I210, false),
        0x15F2 | 0x15F3 | 0x0D9F => ("I225", Family::I225, false),
        0x125B | 0x125C | 0x125D => ("I226", Family::I225, false),
        _ => return None,
    })
}

/// A receive descriptor handed to the hardware ("read" format): the
/// buffer address, and no header buffer. Writing it clears DD.
pub fn rx_read(buffer: u64) -> [u8; 16] {
    let mut d = [0u8; 16];
    d[0..8].copy_from_slice(&buffer.to_le_bytes());
    d
}

/// A completed receive descriptor ("write-back" format).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    pub len: usize,
    pub end_of_packet: bool,
    /// Any of the extended error bits (CRC, symbol, length...).
    pub error: bool,
}

/// Some if the hardware has written this descriptor back (DD set).
pub fn rx_done(d: &[u8; 16]) -> Option<Received> {
    let staterr = u32::from_le_bytes(d[8..12].try_into().unwrap());
    if staterr & 1 == 0 {
        return None;
    }
    let len = u16::from_le_bytes([d[12], d[13]]) as usize;
    Some(Received { len, end_of_packet: staterr & 2 != 0, error: staterr >> 20 != 0 })
}

// Transmit data descriptor fields (second quadword).
const DTYP_DATA: u64 = 0b0011 << 20;
const DCMD_EOP: u64 = 1 << 24;
const DCMD_IFCS: u64 = 1 << 25;
const DCMD_RS: u64 = 1 << 27;
const DCMD_DEXT: u64 = 1 << 29;

/// A one-buffer frame to send: insert the FCS, report status when done.
pub fn tx_data(buffer: u64, len: usize) -> [u8; 16] {
    let mut d = [0u8; 16];
    d[0..8].copy_from_slice(&buffer.to_le_bytes());
    let q1 = len as u64 & 0xFFFF | DTYP_DATA | DCMD_EOP | DCMD_IFCS | DCMD_RS | DCMD_DEXT | (len as u64) << 46;
    d[8..16].copy_from_slice(&q1.to_le_bytes());
    d
}

/// The hardware has sent this frame (DD in the status written back).
pub fn tx_done(d: &[u8; 16]) -> bool {
    d[12] & 1 != 0
}

/// RAL/RAH (receive address 0) → MAC address; None if not valid (AV clear).
pub fn mac_from(ral: u32, rah: u32) -> Option<[u8; 6]> {
    if rah & (1 << 31) == 0 {
        return None;
    }
    let l = ral.to_le_bytes();
    let h = rah.to_le_bytes();
    Some([l[0], l[1], l[2], l[3], h[0], h[1]])
}

/// Link speed from STATUS bits 7:6 (and bit 22 on I225 for 2.5 Gb/s).
pub fn speed_mbps(status: u32, family: Family) -> u32 {
    if family == Family::I225 && status & (1 << 22) != 0 {
        return 2500;
    }
    match (status >> 6) & 3 {
        0 => 10,
        1 => 100,
        _ => 1000,
    }
}
