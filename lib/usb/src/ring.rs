//! Producer rings (command and transfer rings, ending in a Link TRB) and
//! the consumer side of an event ring, with xHCI's cycle-bit protocol
//! (xHCI 1.2 §4.9).

use crate::trb::{CHAIN, CYCLE, Trb};

/// Where a ring's TRBs live. The driver reads and writes DMA memory with
/// volatile accesses; tests use plain byte slices.
pub trait TrbMem {
    fn read_trb(&self, index: usize) -> Trb;
    fn write_trb(&mut self, index: usize, t: Trb);
}

impl TrbMem for [u8] {
    fn read_trb(&self, index: usize) -> Trb {
        Trb::from_bytes(&self[index * 16..index * 16 + 16])
    }
    fn write_trb(&mut self, index: usize, t: Trb) {
        self[index * 16..index * 16 + 16].copy_from_slice(&t.to_bytes());
    }
}

/// A ring the driver produces into (commands or transfers).
#[derive(Clone, Debug)]
pub struct Ring {
    pub phys: u64,
    pub slots: usize,
    pub enqueue: usize,
    pub cycle: bool,
}

impl Ring {
    /// A ring of `slots` TRBs at `phys`; the last slot is the Link TRB back
    /// to the start. The memory must be zeroed.
    pub fn new(phys: u64, slots: usize) -> Ring {
        Ring { phys, slots, enqueue: 0, cycle: true }
    }
    fn with_cycle(t: Trb, cycle: bool) -> Trb {
        Trb { control: (t.control & !CYCLE) | cycle as u32, ..t }
    }
    /// Moves past the slot just written; at the end, hands the Link TRB to
    /// the controller (chained if a TD continues across it) and wraps.
    fn advance<M: TrbMem + ?Sized>(&mut self, mem: &mut M, chain: bool) {
        self.enqueue += 1;
        if self.enqueue == self.slots - 1 {
            let mut link = Trb::link(self.phys);
            if chain {
                link.control |= CHAIN;
            }
            mem.write_trb(self.slots - 1, Self::with_cycle(link, self.cycle));
            self.cycle = !self.cycle;
            self.enqueue = 0;
        }
    }
    /// Queues one TRB; returns its bus address.
    pub fn push<M: TrbMem + ?Sized>(&mut self, mem: &mut M, t: Trb) -> u64 {
        self.push_td(mem, &[t])
    }
    /// Queues a TD (one or more TRBs). The first TRB is made valid last, so
    /// the controller never sees half a TD. Returns the last TRB's address.
    pub fn push_td<M: TrbMem + ?Sized>(&mut self, mem: &mut M, trbs: &[Trb]) -> u64 {
        self.push_td_each(mem, trbs).last().copied().unwrap_or(0)
    }
    /// Like [`Ring::push_td`], returning every TRB's bus address (events
    /// for a short packet point at the TRB it happened in).
    pub fn push_td_each<M: TrbMem + ?Sized>(&mut self, mem: &mut M, trbs: &[Trb]) -> alloc::vec::Vec<u64> {
        let (first_at, first_cycle) = (self.enqueue, self.cycle);
        let mut at_each = alloc::vec::Vec::with_capacity(trbs.len());
        for (i, t) in trbs.iter().enumerate() {
            let at = self.enqueue;
            // The first TRB is written with the wrong cycle bit for now.
            let cycle = if i == 0 { !self.cycle } else { self.cycle };
            mem.write_trb(at, Self::with_cycle(*t, cycle));
            at_each.push(self.phys + at as u64 * 16);
            self.advance(mem, t.control & CHAIN != 0);
        }
        if let Some(t) = trbs.first() {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            mem.write_trb(first_at, Self::with_cycle(*t, first_cycle));
        }
        at_each
    }
    /// The address the next TRB will be written at, with the cycle state
    /// (for Set TR Dequeue Pointer).
    pub fn dequeue_pointer(&self) -> (u64, bool) {
        (self.phys + self.enqueue as u64 * 16, self.cycle)
    }
}

/// The driver's side of an event ring (one segment).
#[derive(Clone, Debug)]
pub struct EventRing {
    pub phys: u64,
    pub slots: usize,
    pub dequeue: usize,
    pub cycle: bool,
}

impl EventRing {
    pub fn new(phys: u64, slots: usize) -> EventRing {
        EventRing { phys, slots, dequeue: 0, cycle: true }
    }
    /// The next event, if the controller has written one.
    pub fn pop<M: TrbMem + ?Sized>(&mut self, mem: &M) -> Option<Trb> {
        let t = mem.read_trb(self.dequeue);
        if t.cycle() != self.cycle {
            return None;
        }
        self.dequeue += 1;
        if self.dequeue == self.slots {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }
        Some(t)
    }
    /// The value for ERDP after consuming events.
    pub fn dequeue_pointer(&self) -> u64 {
        self.phys + self.dequeue as u64 * 16
    }
}
