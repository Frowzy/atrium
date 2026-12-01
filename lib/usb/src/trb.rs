//! Transfer Request Blocks: the 16-byte unit of every xHCI ring
//! (xHCI 1.2 §6.4).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trb {
    pub param: u64,
    pub status: u32,
    pub control: u32,
}

// TRB types (control bits 15:10).
pub const NORMAL: u32 = 1;
pub const SETUP_STAGE: u32 = 2;
pub const DATA_STAGE: u32 = 3;
pub const STATUS_STAGE: u32 = 4;
pub const LINK: u32 = 6;
pub const NOOP: u32 = 8;
pub const ENABLE_SLOT: u32 = 9;
pub const DISABLE_SLOT: u32 = 10;
pub const ADDRESS_DEVICE: u32 = 11;
pub const CONFIGURE_ENDPOINT: u32 = 12;
pub const EVALUATE_CONTEXT: u32 = 13;
pub const RESET_ENDPOINT: u32 = 14;
pub const STOP_ENDPOINT: u32 = 15;
pub const SET_TR_DEQUEUE: u32 = 16;
pub const NOOP_COMMAND: u32 = 23;
pub const TRANSFER_EVENT: u32 = 32;
pub const COMMAND_COMPLETION: u32 = 33;
pub const PORT_STATUS_CHANGE: u32 = 34;
pub const HOST_CONTROLLER: u32 = 37;

// Control bits.
pub const CYCLE: u32 = 1 << 0;
pub const TOGGLE_CYCLE: u32 = 1 << 1; // Link TRBs
pub const ISP: u32 = 1 << 2; // interrupt on short packet
pub const CHAIN: u32 = 1 << 4;
pub const IOC: u32 = 1 << 5; // interrupt on completion
pub const IDT: u32 = 1 << 6; // immediate data
pub const DIR_IN: u32 = 1 << 16; // Data and Status Stage TRBs

// Completion codes (§6.4.5).
pub const SUCCESS: u8 = 1;
pub const DATA_BUFFER_ERROR: u8 = 2;
pub const BABBLE: u8 = 3;
pub const TRANSACTION_ERROR: u8 = 4;
pub const TRB_ERROR: u8 = 5;
pub const STALL: u8 = 6;
pub const SHORT_PACKET: u8 = 13;

/// Largest buffer one transfer TRB may carry, and the boundary it may not cross.
pub const MAX_TRB_BYTES: u64 = 64 * 1024;

impl Trb {
    pub fn kind(&self) -> u32 {
        (self.control >> 10) & 0x3F
    }
    pub fn cycle(&self) -> bool {
        self.control & CYCLE != 0
    }
    pub fn with_type(kind: u32) -> Trb {
        Trb { param: 0, status: 0, control: kind << 10 }
    }

    pub fn link(target: u64) -> Trb {
        Trb { param: target, status: 0, control: LINK << 10 | TOGGLE_CYCLE }
    }
    /// A Normal TRB (bulk and interrupt data).
    pub fn normal(buffer: u64, len: u32, chain: bool) -> Trb {
        Trb { param: buffer, status: len & 0x1FFFF, control: NORMAL << 10 | ISP | if chain { CHAIN } else { IOC } }
    }
    pub fn setup_stage(setup: &crate::setup::Setup) -> Trb {
        // Transfer type: 0 no data, 2 OUT data, 3 IN data.
        let trt = match (setup.length, setup.is_in()) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        Trb { param: setup.as_u64(), status: 8, control: SETUP_STAGE << 10 | IDT | trt << 16 }
    }
    pub fn data_stage(buffer: u64, len: u32, data_in: bool) -> Trb {
        Trb { param: buffer, status: len & 0x1FFFF, control: DATA_STAGE << 10 | ISP | if data_in { DIR_IN } else { 0 } }
    }
    /// The status stage runs opposite to the data (IN when there is none).
    pub fn status_stage(data_in: bool, had_data: bool) -> Trb {
        let dir_in = !had_data || !data_in;
        Trb { param: 0, status: 0, control: STATUS_STAGE << 10 | IOC | if dir_in { DIR_IN } else { 0 } }
    }
    pub fn enable_slot() -> Trb {
        Trb::with_type(ENABLE_SLOT)
    }
    pub fn disable_slot(slot: u8) -> Trb {
        Trb { control: DISABLE_SLOT << 10 | (slot as u32) << 24, ..Trb::default() }
    }
    pub fn address_device(input: u64, slot: u8) -> Trb {
        Trb { param: input, status: 0, control: ADDRESS_DEVICE << 10 | (slot as u32) << 24 }
    }
    pub fn configure_endpoint(input: u64, slot: u8) -> Trb {
        Trb { param: input, status: 0, control: CONFIGURE_ENDPOINT << 10 | (slot as u32) << 24 }
    }
    pub fn evaluate_context(input: u64, slot: u8) -> Trb {
        Trb { param: input, status: 0, control: EVALUATE_CONTEXT << 10 | (slot as u32) << 24 }
    }
    pub fn reset_endpoint(slot: u8, dci: u8) -> Trb {
        Trb { param: 0, status: 0, control: RESET_ENDPOINT << 10 | (dci as u32) << 16 | (slot as u32) << 24 }
    }
    /// Points an endpoint's ring at `dequeue` with cycle state `cycle`.
    pub fn set_tr_dequeue(slot: u8, dci: u8, dequeue: u64, cycle: bool) -> Trb {
        Trb { param: dequeue | cycle as u64, status: 0, control: SET_TR_DEQUEUE << 10 | (dci as u32) << 16 | (slot as u32) << 24 }
    }

    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&self.param.to_le_bytes());
        b[8..12].copy_from_slice(&self.status.to_le_bytes());
        b[12..16].copy_from_slice(&self.control.to_le_bytes());
        b
    }
    pub fn from_bytes(b: &[u8]) -> Trb {
        Trb {
            param: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            status: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            control: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        }
    }
}

/// A decoded event TRB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A transfer finished: slot, endpoint (DCI), completion code, the TRB
    /// it refers to, and the bytes *not* transferred.
    Transfer { slot: u8, dci: u8, code: u8, trb: u64, residue: u32 },
    /// A command finished: completion code, the command TRB, and the slot
    /// it concerns (Enable Slot returns the new one here).
    Command { code: u8, trb: u64, slot: u8 },
    /// Something changed on a root port (1-based).
    Port { port: u8 },
    Other { kind: u32 },
}

pub fn event(t: &Trb) -> Event {
    let code = (t.status >> 24) as u8;
    let slot = (t.control >> 24) as u8;
    match t.kind() {
        TRANSFER_EVENT => Event::Transfer { slot, dci: ((t.control >> 16) & 0x1F) as u8, code, trb: t.param, residue: t.status & 0xFF_FFFF },
        COMMAND_COMPLETION => Event::Command { code, trb: t.param, slot },
        PORT_STATUS_CHANGE => Event::Port { port: (t.param >> 24) as u8 },
        kind => Event::Other { kind },
    }
}

/// Splits a physically contiguous buffer into transfer TRB pieces that
/// don't cross a 64 KiB boundary: (address, length) pairs.
pub fn pieces(phys: u64, len: u64) -> alloc::vec::Vec<(u64, u32)> {
    let mut out = alloc::vec::Vec::new();
    let (mut at, end) = (phys, phys + len);
    while at < end {
        let boundary = (at / MAX_TRB_BYTES + 1) * MAX_TRB_BYTES;
        let next = boundary.min(end);
        out.push((at, (next - at) as u32));
        at = next;
    }
    out
}
