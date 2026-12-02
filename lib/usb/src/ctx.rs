//! xHCI device and input contexts (xHCI 1.2 §6.2). Contexts are 32 bytes,
//! or 64 when the controller sets HCCPARAMS1.CSZ.

use crate::desc::{Endpoint, Transfer};
use crate::hub::Location;

/// What a hub's slot context says about it (xHCI 1.2 §6.2.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HubInfo {
    pub ports: u8,
    pub think_time: u8,
}

// Port speed IDs (default Protocol Speed ID mapping, §7.2.1).
pub const FULL_SPEED: u8 = 1;
pub const LOW_SPEED: u8 = 2;
pub const HIGH_SPEED: u8 = 3;
pub const SUPER_SPEED: u8 = 4;
pub const SUPER_SPEED_PLUS: u8 = 5;

pub fn speed_name(speed: u8) -> &'static str {
    match speed {
        FULL_SPEED => "full-speed",
        LOW_SPEED => "low-speed",
        HIGH_SPEED => "high-speed",
        SUPER_SPEED => "SuperSpeed",
        SUPER_SPEED_PLUS => "SuperSpeed+",
        _ => "unknown-speed",
    }
}

/// The control endpoint's max packet size before the device descriptor is
/// read (full-speed devices may use 8-64; 8 is always safe to start with).
pub fn default_max_packet0(speed: u8) -> u16 {
    match speed {
        LOW_SPEED | FULL_SPEED => 8,
        HIGH_SPEED => 64,
        _ => 512,
    }
}

/// bMaxPacketSize0 as found in the device descriptor (an exponent from USB 3).
pub fn max_packet0_from_descriptor(speed: u8, value: u8) -> u16 {
    if speed >= SUPER_SPEED { 1u16 << value.min(9) } else { value as u16 }
}

// Endpoint types (§6.2.3, EP Type field).
pub const EP_CONTROL: u32 = 4;

pub fn endpoint_type(e: &Endpoint) -> u32 {
    let base = match e.transfer {
        Transfer::Control => return EP_CONTROL,
        Transfer::Isochronous => 1,
        Transfer::Bulk => 2,
        Transfer::Interrupt => 3,
    };
    if e.is_in() { base + 4 } else { base }
}

/// The Interval field: the service period is 2^Interval × 125 µs.
pub fn interval(speed: u8, e: &Endpoint) -> u8 {
    match (e.transfer, speed) {
        (Transfer::Bulk | Transfer::Control, _) => 0,
        // Full/low-speed interrupt: bInterval is in frames (1 ms = 8 microframes).
        (Transfer::Interrupt, FULL_SPEED | LOW_SPEED) => {
            let micro = (e.interval.max(1) as u32) * 8;
            (31 - micro.leading_zeros()).clamp(3, 10) as u8
        }
        // Full-speed isochronous and every high/SuperSpeed periodic endpoint:
        // bInterval is already an exponent (1-16).
        _ => e.interval.clamp(1, 16) - 1,
    }
}

/// An input context in a byte buffer: control, slot, then 31 endpoints.
pub struct Input<'a> {
    pub buf: &'a mut [u8],
    pub size: usize,
}

impl Input<'_> {
    pub const fn bytes(ctx_size: usize) -> usize {
        33 * ctx_size
    }
    fn put(&mut self, off: usize, dword: usize, v: u32) {
        let at = off + dword * 4;
        self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn get(&self, off: usize, dword: usize) -> u32 {
        let at = off + dword * 4;
        u32::from_le_bytes(self.buf[at..at + 4].try_into().unwrap())
    }
    pub fn clear(&mut self) {
        self.buf[..Self::bytes(self.size)].fill(0);
    }
    /// Which contexts the command looks at: bit 0 = slot, bit n = DCI n.
    pub fn set_add(&mut self, flags: u32) {
        self.put(0, 1, flags);
    }
    pub fn set_drop(&mut self, flags: u32) {
        self.put(0, 0, flags);
    }
    /// The slot context: speed, root hub port (1-based), and the highest
    /// endpoint DCI in use.
    pub fn slot(&mut self, speed: u8, root_port: u8, entries: u8) {
        self.slot_at(speed, &Location::root(root_port), entries, None);
    }
    /// The slot context for a device anywhere in the tree: its route string
    /// and translator, and if it is a hub, its ports and TT think time.
    pub fn slot_at(&mut self, speed: u8, at: &Location, entries: u8, hub: Option<HubInfo>) {
        let off = self.size;
        let is_hub = hub.is_some() as u32;
        let h = hub.unwrap_or_default();
        self.put(off, 0, (at.route & 0xFFFFF) | (speed as u32) << 20 | is_hub << 26 | (entries as u32) << 27);
        self.put(off, 1, (at.root_port as u32) << 16 | (h.ports as u32) << 24);
        let (tt_slot, tt_port) = at.tt.unwrap_or((0, 0));
        self.put(off, 2, tt_slot as u32 | (tt_port as u32) << 8 | ((h.think_time & 3) as u32) << 16);
        self.put(off, 3, 0);
    }
    /// Updates only the Context Entries field of the slot context.
    pub fn slot_entries(&mut self, entries: u8) {
        let off = self.size;
        let d0 = self.get(off, 0) & !(0x1F << 27);
        self.put(off, 0, d0 | (entries as u32) << 27);
    }
    /// An endpoint context: type, max packet, burst, interval, and its ring
    /// (dequeue pointer with the cycle state).
    pub fn endpoint(&mut self, dci: u8, ep_type: u32, max_packet: u16, max_burst: u8, interval: u8, ring: u64, avg_trb: u16) {
        let off = (1 + dci as usize) * self.size;
        self.put(off, 0, (interval as u32) << 16);
        // CErr = 3 (retry up to three times), except isochronous.
        let cerr = if ep_type == 1 || ep_type == 5 { 0 } else { 3 };
        self.put(off, 1, cerr << 1 | ep_type << 3 | (max_burst as u32) << 8 | (max_packet as u32) << 16);
        self.put(off, 2, (ring as u32) | 1); // DCS = 1: the ring starts with cycle state 1
        self.put(off, 3, (ring >> 32) as u32);
        let esit = if ep_type == 3 || ep_type == 7 { max_packet as u32 * (max_burst as u32 + 1) } else { 0 };
        self.put(off, 4, avg_trb as u32 | (esit & 0xFFFF) << 16);
    }
    /// Changes the control endpoint's max packet size (for Evaluate Context).
    pub fn ep0_max_packet(&mut self, max_packet: u16) {
        let off = 2 * self.size;
        let d1 = self.get(off, 1) & 0xFFFF;
        self.put(off, 1, d1 | (max_packet as u32) << 16);
    }
}

/// Reads from an output (device) context: slot state and USB address.
pub fn slot_state(device_ctx: &[u8]) -> (u8, u8) {
    let d3 = u32::from_le_bytes(device_ctx[12..16].try_into().unwrap());
    ((d3 >> 27) as u8, d3 as u8)
}
