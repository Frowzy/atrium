//! Standard descriptors (USB 2.0 §9.6, USB 3.2 §9.6.7, HID §6.2.1).

use alloc::string::String;
use alloc::vec::Vec;

pub const CLASS_HID: u8 = 3;
pub const CLASS_MASS_STORAGE: u8 = 8;
pub const CLASS_HUB: u8 = 9;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub usb_version: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub max_packet0: u8,
    pub vendor: u16,
    pub product: u16,
    pub manufacturer_index: u8,
    pub product_index: u8,
    pub serial_index: u8,
    pub configurations: u8,
}

/// Parses a device descriptor; only the first 8 bytes are needed for
/// `max_packet0`, so a short read is accepted with the rest zeroed.
pub fn device(b: &[u8]) -> Option<Device> {
    if b.len() < 8 || b[1] != 1 {
        return None;
    }
    let mut d = [0u8; 18];
    let n = b.len().min(18);
    d[..n].copy_from_slice(&b[..n]);
    Some(Device {
        usb_version: u16::from_le_bytes([d[2], d[3]]),
        class: d[4],
        subclass: d[5],
        protocol: d[6],
        max_packet0: d[7],
        vendor: u16::from_le_bytes([d[8], d[9]]),
        product: u16::from_le_bytes([d[10], d[11]]),
        manufacturer_index: d[14],
        product_index: d[15],
        serial_index: d[16],
        configurations: d[17],
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// bEndpointAddress: number in bits 0-3, bit 7 set for IN.
    pub address: u8,
    pub transfer: Transfer,
    pub max_packet: u16,
    pub interval: u8,
    /// SuperSpeed companion: bMaxBurst (0 when absent).
    pub max_burst: u8,
}

impl Endpoint {
    pub fn number(&self) -> u8 {
        self.address & 0x0F
    }
    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }
    /// The xHCI Device Context Index: 2·n for OUT, 2·n + 1 for IN.
    pub fn dci(&self) -> u8 {
        self.number() * 2 + self.is_in() as u8
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub value: u8,
    pub total_length: u16,
    pub interfaces: Vec<Interface>,
}

/// Parses a whole configuration descriptor (with its interfaces and
/// endpoints). Unknown descriptors are skipped; alternate settings other
/// than 0 are ignored.
pub fn config(b: &[u8]) -> Option<Config> {
    if b.len() < 9 || b[1] != 2 {
        return None;
    }
    let total = u16::from_le_bytes([b[2], b[3]]);
    let mut c = Config { value: b[5], total_length: total, interfaces: Vec::new() };
    let end = (total as usize).min(b.len());
    let mut at = b[0] as usize;
    let mut current: Option<Interface> = None;
    while at + 2 <= end {
        let len = b[at] as usize;
        if len < 2 || at + len > end {
            break;
        }
        let d = &b[at..at + len];
        match d[1] {
            4 if len >= 9 => {
                if let Some(i) = current.take().filter(|i| i.alternate == 0) {
                    c.interfaces.push(i);
                }
                current = Some(Interface { number: d[2], alternate: d[3], class: d[5], subclass: d[6], protocol: d[7], endpoints: Vec::new() });
            }
            5 if len >= 7 => {
                if let Some(i) = current.as_mut() {
                    let transfer = match d[3] & 3 {
                        0 => Transfer::Control,
                        1 => Transfer::Isochronous,
                        2 => Transfer::Bulk,
                        _ => Transfer::Interrupt,
                    };
                    i.endpoints.push(Endpoint { address: d[2], transfer, max_packet: u16::from_le_bytes([d[4], d[5]]) & 0x7FF, interval: d[6], max_burst: 0 });
                }
            }
            0x30 if len >= 6 => {
                if let Some(e) = current.as_mut().and_then(|i| i.endpoints.last_mut()) {
                    e.max_burst = d[2];
                }
            }
            _ => {}
        }
        at += len;
    }
    if let Some(i) = current.filter(|i| i.alternate == 0) {
        c.interfaces.push(i);
    }
    Some(c)
}

/// Decodes a string descriptor (UTF-16LE after the 2-byte header).
pub fn string(b: &[u8]) -> Option<String> {
    if b.len() < 2 || b[1] != 3 {
        return None;
    }
    let n = (b[0] as usize).min(b.len());
    let units: Vec<u16> = b[2..n].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect::<String>().trim().into())
}

/// The first language a device's string descriptor 0 offers.
pub fn first_language(b: &[u8]) -> Option<u16> {
    if b.len() >= 4 && b[1] == 3 { Some(u16::from_le_bytes([b[2], b[3]])) } else { None }
}
