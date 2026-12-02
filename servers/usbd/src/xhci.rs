//! The xHCI controller: registers, rings, slots and transfers
//! (xHCI 1.2 §4 and §5).

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use rt::{DmaBuffer, Handle, pci, println};
use usb::ctx::{self, HubInfo, Input};
use usb::hub::Location;
use usb::desc;
use usb::ring::{EventRing, Ring, TrbMem};
use usb::setup::Setup;
use usb::trb::{self, Event, Trb};

pub type Endpoint = desc::Endpoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotXhci,
    Sys,
    NoMemory,
    Timeout,
    /// The controller stopped (host system error or internal error).
    Halted,
    /// A command failed with this completion code.
    Command(u8),
    /// A transfer failed with this completion code.
    Transfer(u8),
    Stall,
    PortReset,
    Descriptor,
    /// SCSI said "check condition".
    Scsi,
    /// Bulk-Only Transport went out of step (the device was reset).
    Protocol,
    Range,
    BlockSize(u32),
    Unsupported,
}

impl From<rt::Error> for Error {
    fn from(_: rt::Error) -> Self {
        Error::Sys
    }
}

/// TRBs in DMA memory, read and written with volatile accesses.
struct Dma(*mut u8);

impl TrbMem for Dma {
    fn read_trb(&self, index: usize) -> Trb {
        let p = unsafe { self.0.add(index * 16) } as *const u32;
        let w = unsafe { [read_volatile(p), read_volatile(p.add(1)), read_volatile(p.add(2)), read_volatile(p.add(3))] };
        Trb { param: w[0] as u64 | (w[1] as u64) << 32, status: w[2], control: w[3] }
    }
    fn write_trb(&mut self, index: usize, t: Trb) {
        let p = unsafe { self.0.add(index * 16) } as *mut u32;
        unsafe {
            write_volatile(p, t.param as u32);
            write_volatile(p.add(1), (t.param >> 32) as u32);
            write_volatile(p.add(2), t.status);
            write_volatile(p.add(3), t.control);
        }
    }
}

const RING_TRBS: usize = 256; // one 4 KiB page

struct TransferRing {
    ring: Ring,
    mem: DmaBuffer,
}

impl TransferRing {
    fn new() -> Result<TransferRing, Error> {
        let mem = DmaBuffer::new(RING_TRBS * 16).map_err(|_| Error::NoMemory)?;
        mem.slice().fill(0);
        Ok(TransferRing { ring: Ring::new(mem.phys, RING_TRBS), mem })
    }
    fn push_td(&mut self, trbs: &[Trb]) -> Vec<u64> {
        self.ring.push_td_each(&mut Dma(self.mem.virt), trbs)
    }
}

struct Slot {
    id: u8,
    at: Location,
    /// Set once the device turns out to be a hub.
    hub: Option<HubInfo>,
    speed: u8,
    max_packet0: u16,
    /// The device (output) context the controller writes.
    _out: DmaBuffer,
    input: DmaBuffer,
    /// Control-transfer data.
    ctrl: DmaBuffer,
    /// Transfer rings by Device Context Index (1 = the control endpoint).
    rings: Vec<(u8, TransferRing)>,
}

impl Slot {
    fn ring(&mut self, dci: u8) -> Result<&mut TransferRing, Error> {
        self.rings.iter_mut().find(|(d, _)| *d == dci).map(|(_, r)| r).ok_or(Error::Range)
    }
}

pub struct Xhci {
    regs: *mut u8,
    op: usize,
    rt: usize,
    db: usize,
    pub ports: u8,
    ctx_size: usize,
    dcbaa: DmaBuffer,
    _scratch: Vec<DmaBuffer>,
    cmd: Ring,
    cmd_mem: DmaBuffer,
    evt: EventRing,
    evt_mem: DmaBuffer,
    _erst: DmaBuffer,
    pub irq: Handle,
    /// Events that arrived while waiting for something else.
    pub pending: VecDeque<Event>,
    slots: Vec<Slot>,
    /// Ports that speak USB 3 (from the Supported Protocol capabilities).
    usb3: [bool; 256],
}

// Operational registers.
const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const PAGESIZE: usize = 0x08;
const CRCR: usize = 0x18;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const STS_HALTED: u32 = 1 << 0;
const STS_HSE: u32 = 1 << 2;
const STS_CNR: u32 = 1 << 11;
const STS_HCE: u32 = 1 << 12;
// PORTSC.
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PP: u32 = 1 << 9;
const PORT_PRC: u32 = 1 << 21;
/// The change bits (write 1 to clear): CSC, PEC, WRC, OCC, PRC, PLC, CEC.
const PORT_CHANGES: u32 = 0x7F << 17;
/// Bits that keep their value when written back: PP, PIC, and the wake enables.
const PORT_PRESERVE: u32 = PORT_PP | 3 << 14 | 7 << 25;

impl Xhci {
    fn r32(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn w32(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }
    fn w64(&self, off: usize, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32);
    }
    fn op_r(&self, off: usize) -> u32 {
        self.r32(self.op + off)
    }
    fn op_w(&self, off: usize, v: u32) {
        self.w32(self.op + off, v)
    }
    fn portsc_at(&self, port: u8) -> usize {
        self.op + 0x400 + 0x10 * (port as usize - 1)
    }
    pub fn portsc(&self, port: u8) -> u32 {
        self.r32(self.portsc_at(port))
    }
    fn wait_until(&self, what: &str, timeout_us: u64, mut done: impl FnMut(&Self) -> bool) -> Result<(), Error> {
        let start = rt::now_us();
        while !done(self) {
            if rt::now_us() - start > timeout_us {
                println!("usbd: timed out waiting for {what}");
                return Err(Error::Timeout);
            }
            rt::yield_now();
        }
        Ok(())
    }

    pub fn open(dev: Handle) -> Result<Xhci, Error> {
        let (_, _, class, subclass) = pci::info(dev)?;
        let prog_if = pci::read(dev, 0x09, 1)? as u8;
        if (class, subclass, prog_if) != (0x0C, 0x03, 0x30) {
            return Err(Error::NotXhci);
        }
        let (bar, _) = pci::bar(dev, 0)?;
        let (regs, _) = rt::mem_map(bar)?;
        let cap = |off: usize| unsafe { read_volatile(regs.add(off) as *const u32) };
        let caplength = cap(0) & 0xFF;
        let version = cap(0) >> 16;
        let hcs1 = cap(0x04);
        let hcs2 = cap(0x08);
        let hcc1 = cap(0x10);
        let max_slots = (hcs1 & 0xFF) as u8;
        let ports = (hcs1 >> 24) as u8;
        let scratch_count = ((hcs2 >> 21) & 0x1F) << 5 | (hcs2 >> 27) & 0x1F;
        let ctx_size = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };

        let dcbaa = DmaBuffer::new(4096).map_err(|_| Error::NoMemory)?;
        dcbaa.slice().fill(0);
        let cmd_mem = DmaBuffer::new(RING_TRBS * 16).map_err(|_| Error::NoMemory)?;
        cmd_mem.slice().fill(0);
        let evt_mem = DmaBuffer::new(RING_TRBS * 16).map_err(|_| Error::NoMemory)?;
        evt_mem.slice().fill(0);
        let erst = DmaBuffer::new(64).map_err(|_| Error::NoMemory)?;
        erst.slice().fill(0);
        let mut x = Xhci {
            regs,
            op: caplength as usize,
            rt: (cap(0x18) & !0x1F) as usize,
            db: (cap(0x14) & !0x3) as usize,
            ports,
            ctx_size,
            cmd: Ring::new(cmd_mem.phys, RING_TRBS),
            evt: EventRing::new(evt_mem.phys, RING_TRBS),
            dcbaa,
            _scratch: Vec::new(),
            cmd_mem,
            evt_mem,
            _erst: erst,
            irq: pci::irq(dev, 0)?,
            pending: VecDeque::new(),
            slots: Vec::new(),
            usb3: [false; 256],
        };
        x.extended_capabilities((hcc1 >> 16) as usize * 4);

        // Stop, then reset (§4.2).
        if x.op_r(USBSTS) & STS_HALTED == 0 {
            x.op_w(USBCMD, x.op_r(USBCMD) & !CMD_RUN);
            x.wait_until("the controller to halt", 100_000, |x| x.op_r(USBSTS) & STS_HALTED != 0)?;
        }
        x.op_w(USBCMD, CMD_RESET);
        x.wait_until("the controller reset", 1_000_000, |x| x.op_r(USBCMD) & CMD_RESET == 0 && x.op_r(USBSTS) & STS_CNR == 0)?;

        x.op_w(CONFIG, max_slots as u32);
        // Scratchpad buffers the controller asked for, one page each.
        if scratch_count > 0 {
            let page = 4096usize << (x.op_r(PAGESIZE) & 0xFFFF).trailing_zeros();
            let array = DmaBuffer::new(scratch_count as usize * 8).map_err(|_| Error::NoMemory)?;
            for i in 0..scratch_count as usize {
                let b = DmaBuffer::new(page).map_err(|_| Error::NoMemory)?;
                b.slice().fill(0);
                array.slice()[i * 8..i * 8 + 8].copy_from_slice(&b.phys.to_le_bytes());
                x._scratch.push(b);
            }
            x.dcbaa.slice()[0..8].copy_from_slice(&array.phys.to_le_bytes());
            x._scratch.push(array);
        }
        x.w64(x.op + DCBAAP, x.dcbaa.phys);
        x.w64(x.op + CRCR, x.cmd_mem.phys | 1); // ring cycle state 1

        // Interrupter 0: one event ring segment.
        let erst = x._erst.slice();
        erst[0..8].copy_from_slice(&x.evt_mem.phys.to_le_bytes());
        erst[8..12].copy_from_slice(&(RING_TRBS as u32).to_le_bytes());
        let ir = x.rt + 0x20;
        x.w32(ir + 0x08, 1); // ERSTSZ
        x.w64(ir + 0x18, x.evt_mem.phys); // ERDP
        x.w64(ir + 0x10, x._erst.phys); // ERSTBA (enables the ring)
        x.w32(ir + 0x04, 1000); // IMOD: at most one interrupt per 250 µs
        x.w32(ir, 0b11); // IMAN: clear IP, enable

        x.op_w(USBCMD, CMD_RUN | CMD_INTE);
        x.wait_until("the controller to run", 100_000, |x| x.op_r(USBSTS) & STS_HALTED == 0)?;
        for port in 1..=ports {
            let sc = x.portsc(port);
            if sc & PORT_PP == 0 {
                x.w32(x.portsc_at(port), (sc & PORT_PRESERVE) | PORT_PP);
            }
        }
        let usb3 = (1..=ports).filter(|p| x.usb3[*p as usize]).count();
        println!(
            "usbd: xHCI {}.{} ready: {ports} ports ({usb3} USB 3), {max_slots} slots, {ctx_size}-byte contexts, {scratch_count} scratchpad pages",
            version >> 8,
            (version >> 4) & 0xF
        );
        Ok(x)
    }

    /// Walks the extended capabilities: takes the controller from the
    /// firmware (USB Legacy Support) and notes which ports are USB 3.
    fn extended_capabilities(&mut self, mut at: usize) {
        let mut guard = 0;
        while at != 0 && guard < 64 {
            let head = self.r32(at);
            match head & 0xFF {
                1 => {
                    // BIOS → OS handoff: set "OS owned", wait for "BIOS owned" to clear.
                    self.w32(at, head | 1 << 24);
                    let start = rt::now_us();
                    while self.r32(at) & (1 << 16) != 0 && rt::now_us() - start < 1_000_000 {
                        rt::yield_now();
                    }
                    if self.r32(at) & (1 << 16) != 0 {
                        println!("usbd: the firmware didn't hand over the controller; taking it");
                        self.w32(at, self.r32(at) & !(1 << 16));
                    }
                    // Turn off the firmware's SMIs and clear their status bits.
                    let ctl = self.r32(at + 4);
                    self.w32(at + 4, (ctl & !0xE01F) | 0xE000_0000);
                }
                2 => {
                    let major = head >> 24;
                    let ports = self.r32(at + 8);
                    let (first, count) = ((ports & 0xFF) as usize, ((ports >> 8) & 0xFF) as usize);
                    for p in first..(first + count).min(256) {
                        self.usb3[p] = major >= 3;
                    }
                }
                _ => {}
            }
            let next = ((head >> 8) & 0xFF) as usize * 4;
            at = if next == 0 { 0 } else { at + next };
            guard += 1;
        }
    }

    fn doorbell(&self, slot: u8, target: u8) {
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.w32(self.db + 4 * slot as usize, target as u32);
    }

    /// Pops one event and tells the controller how far we've read.
    fn next_event(&mut self) -> Option<Event> {
        let t = self.evt.pop(&Dma(self.evt_mem.virt))?;
        // ERDP with Event Handler Busy written 1 (to clear it).
        self.w64(self.rt + 0x20 + 0x18, self.evt.dequeue_pointer() | 1 << 3);
        Some(trb::event(&t))
    }

    /// Moves every new event into `pending`.
    pub fn drain(&mut self) {
        while let Some(e) = self.next_event() {
            self.pending.push_back(e);
        }
    }

    /// Waits for the event `want` picks out; others are set aside.
    fn wait_for(&mut self, what: &str, timeout_us: u64, mut want: impl FnMut(&Event) -> bool) -> Result<Event, Error> {
        if let Some(i) = self.pending.iter().position(&mut want) {
            return Ok(self.pending.remove(i).unwrap());
        }
        let start = rt::now_us();
        loop {
            while let Some(e) = self.next_event() {
                if want(&e) {
                    return Ok(e);
                }
                self.pending.push_back(e);
            }
            let sts = self.op_r(USBSTS);
            if sts & (STS_HSE | STS_HCE | STS_HALTED) != 0 {
                println!("usbd: controller stopped (USBSTS {sts:#x})");
                return Err(Error::Halted);
            }
            if rt::now_us() - start > timeout_us {
                println!("usbd: timed out waiting for {what}");
                return Err(Error::Timeout);
            }
            core::hint::spin_loop();
            rt::yield_now();
        }
    }

    /// Runs one command and waits for it; returns the slot from the completion.
    fn command(&mut self, t: Trb) -> Result<u8, Error> {
        let at = self.cmd.push(&mut Dma(self.cmd_mem.virt), t);
        self.doorbell(0, 0);
        match self.wait_for("a command", 1_000_000, |e| matches!(e, Event::Command { trb, .. } if *trb == at))? {
            Event::Command { code: trb::SUCCESS, slot, .. } => Ok(slot),
            Event::Command { code, .. } => Err(Error::Command(code)),
            _ => unreachable!(),
        }
    }

    pub fn connected(&self, port: u8) -> bool {
        self.portsc(port) & PORT_CCS != 0
    }

    pub fn clear_port_changes(&self, port: u8) {
        let sc = self.portsc(port);
        self.w32(self.portsc_at(port), (sc & PORT_PRESERVE) | (sc & PORT_CHANGES));
    }

    /// Resets a root port so the device on it is enabled; returns its speed.
    /// USB 3 ports enable themselves after link training.
    pub fn reset_root_port(&mut self, port: u8) -> Result<u8, Error> {
        let sc = self.portsc(port);
        if !self.usb3[port as usize] || sc & PORT_PED == 0 {
            self.w32(self.portsc_at(port), (sc & PORT_PRESERVE) | PORT_PR);
            self.wait_until("a port reset", 500_000, |x| x.portsc(port) & PORT_PRC != 0 || x.portsc(port) & PORT_CCS == 0)?;
            rt::sleep_us(10_000); // reset recovery (USB 2.0 §7.1.7.5)
        }
        self.clear_port_changes(port);
        let sc = self.portsc(port);
        if sc & (PORT_CCS | PORT_PED) != PORT_CCS | PORT_PED {
            return Err(Error::PortReset);
        }
        Ok(((sc >> 10) & 0xF) as u8)
    }

    /// Gets a slot for a device whose port has been reset (on the root hub
    /// or a hub's), and addresses it; returns the slot.
    pub fn address_device(&mut self, at: Location, speed: u8) -> Result<u8, Error> {
        let id = self.command(Trb::enable_slot())?;
        let made = (|| {
            let out = DmaBuffer::new(4096).map_err(|_| Error::NoMemory)?;
            out.slice().fill(0);
            let input = DmaBuffer::new(4096).map_err(|_| Error::NoMemory)?;
            let ctrl = DmaBuffer::new(4096).map_err(|_| Error::NoMemory)?;
            let ep0 = TransferRing::new()?;
            Ok::<_, Error>((out, input, ctrl, ep0))
        })();
        let (out, input, ctrl, ep0) = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = self.command(Trb::disable_slot(id));
                return Err(e);
            }
        };
        self.dcbaa.slice()[id as usize * 8..id as usize * 8 + 8].copy_from_slice(&out.phys.to_le_bytes());
        let max_packet0 = ctx::default_max_packet0(speed);
        {
            let mut i = Input { buf: input.slice(), size: self.ctx_size };
            i.clear();
            i.set_add(0b11);
            i.slot_at(speed, &at, 1, None);
            i.endpoint(1, ctx::EP_CONTROL, max_packet0, 0, 0, ep0.mem.phys, 8);
        }
        let input_phys = input.phys;
        self.slots.push(Slot { id, at, hub: None, speed, max_packet0, _out: out, input, ctrl, rings: alloc::vec![(1, ep0)] });
        if let Err(e) = self.command(Trb::address_device(input_phys, id)) {
            self.disable_slot(id);
            return Err(e);
        }
        rt::sleep_us(2_000); // SET_ADDRESS recovery
        Ok(id)
    }

    /// Marks a slot as a hub; the next Configure Endpoint tells the
    /// controller (it needs to know before devices behind it are addressed).
    pub fn set_hub(&mut self, id: u8, hub: HubInfo) -> Result<(), Error> {
        self.slot(id)?.hub = Some(hub);
        Ok(())
    }

    pub fn disable_slot(&mut self, id: u8) {
        let _ = self.command(Trb::disable_slot(id));
        self.dcbaa.slice()[id as usize * 8..id as usize * 8 + 8].fill(0);
        self.slots.retain(|s| s.id != id);
        self.pending.retain(|e| !matches!(e, Event::Transfer { slot, .. } if *slot == id));
    }

    fn slot(&mut self, id: u8) -> Result<&mut Slot, Error> {
        self.slots.iter_mut().find(|s| s.id == id).ok_or(Error::Range)
    }

    /// Updates the control endpoint's max packet size (full-speed devices
    /// only say theirs in the device descriptor).
    pub fn set_max_packet0(&mut self, id: u8, max_packet: u16) -> Result<(), Error> {
        let size = self.ctx_size;
        let s = self.slot(id)?;
        if s.max_packet0 == max_packet || max_packet == 0 {
            return Ok(());
        }
        s.max_packet0 = max_packet;
        let ring = s.ring(1)?.mem.phys;
        let phys = s.input.phys;
        let mut i = Input { buf: s.input.slice(), size };
        i.clear();
        i.set_add(0b10);
        i.endpoint(1, ctx::EP_CONTROL, max_packet, 0, 0, ring, 8);
        self.command(Trb::evaluate_context(phys, id)).map(|_| ())
    }

    /// Adds endpoints to a configured device and gives each a ring.
    pub fn configure_endpoints(&mut self, id: u8, speed: u8, eps: &[Endpoint]) -> Result<(), Error> {
        let size = self.ctx_size;
        let s = self.slot(id)?;
        let (at, hub) = (s.at, s.hub);
        let mut flags = 1u32;
        let mut entries = 1u8;
        for e in eps {
            if s.rings.iter().all(|(d, _)| *d != e.dci()) {
                s.rings.push((e.dci(), TransferRing::new()?));
            }
            flags |= 1 << e.dci();
            entries = entries.max(e.dci());
        }
        let phys = s.input.phys;
        let rings: Vec<(u8, u64)> = s.rings.iter().map(|(d, r)| (*d, r.mem.phys)).collect();
        let mut i = Input { buf: s.input.slice(), size };
        i.clear();
        i.set_add(flags);
        i.slot_at(speed, &at, entries, hub);
        for e in eps {
            let ring = rings.iter().find(|(d, _)| *d == e.dci()).map(|(_, p)| *p).unwrap_or(0);
            let avg = if e.transfer == desc::Transfer::Bulk { 3072 } else { e.max_packet };
            i.endpoint(e.dci(), ctx::endpoint_type(e), e.max_packet, e.max_burst, ctx::interval(speed, e), ring, avg);
        }
        self.command(Trb::configure_endpoint(phys, id)).map(|_| ())
    }

    /// A control transfer on the default endpoint; returns the data read.
    fn control(&mut self, id: u8, setup: Setup) -> Result<Vec<u8>, Error> {
        let s = self.slot(id)?;
        let len = (setup.length as usize).min(4096);
        let data_in = setup.is_in();
        let phys = s.ctrl.phys;
        let mut trbs = alloc::vec![Trb::setup_stage(&setup)];
        if len > 0 {
            trbs.push(Trb::data_stage(phys, len as u32, data_in));
        }
        trbs.push(Trb::status_stage(data_in, len > 0));
        let at = s.ring(1)?.push_td(&trbs);
        self.doorbell(id, 1);
        let mut got = len;
        loop {
            let ev = self.wait_for("a control transfer", 1_000_000, |e| matches!(e, Event::Transfer { slot, dci: 1, trb, .. } if *slot == id && at.contains(trb)))?;
            let Event::Transfer { code, trb: which, residue, .. } = ev else { unreachable!() };
            match code {
                trb::SUCCESS | trb::SHORT_PACKET => {
                    if len > 0 && which == at[1] {
                        got = len.saturating_sub(residue as usize);
                    }
                    if which == *at.last().unwrap() {
                        break;
                    }
                }
                trb::STALL => {
                    self.recover(id, 1)?;
                    return Err(Error::Stall);
                }
                code => {
                    let _ = self.recover(id, 1);
                    return Err(Error::Transfer(code));
                }
            }
        }
        let s = self.slot(id)?;
        Ok(s.ctrl.slice()[..got].to_vec())
    }

    pub fn control_in(&mut self, id: u8, setup: Setup) -> Result<Vec<u8>, Error> {
        self.control(id, setup)
    }

    pub fn control_out(&mut self, id: u8, setup: Setup) -> Result<(), Error> {
        self.control(id, setup).map(|_| ())
    }

    /// Queues one IN transfer and returns at once (interrupt endpoints:
    /// the completion arrives as an event later).
    pub fn queue_in(&mut self, id: u8, dci: u8, phys: u64, len: u32) -> Result<(), Error> {
        self.slot(id)?.ring(dci)?.push_td(&[Trb::normal(phys, len, false)]);
        self.doorbell(id, dci);
        Ok(())
    }

    /// A bulk transfer; returns the bytes moved. Waits up to 5 s.
    pub fn bulk(&mut self, id: u8, dci: u8, phys: u64, len: u32) -> Result<usize, Error> {
        let pieces = trb::pieces(phys, len as u64);
        let n = pieces.len();
        let trbs: Vec<Trb> = pieces.iter().enumerate().map(|(i, (p, l))| Trb::normal(*p, *l, i + 1 < n)).collect();
        let at = self.slot(id)?.ring(dci)?.push_td(&trbs);
        self.doorbell(id, dci);
        let ev = match self.wait_for("a bulk transfer", 5_000_000, |e| matches!(e, Event::Transfer { slot, dci: d, trb, .. } if *slot == id && *d == dci && at.contains(trb))) {
            Ok(e) => e,
            Err(Error::Timeout) => {
                // Take the TD off the ring so the next one isn't stuck behind it.
                let _ = self.command(Trb::with_type(trb::STOP_ENDPOINT).with_slot_dci(id, dci));
                let _ = self.skip_to_enqueue(id, dci);
                return Err(Error::Timeout);
            }
            Err(e) => return Err(e),
        };
        let Event::Transfer { code, trb: which, residue, .. } = ev else { unreachable!() };
        match code {
            trb::SUCCESS | trb::SHORT_PACKET => {
                let k = at.iter().position(|a| *a == which).unwrap_or(n - 1);
                let before: usize = pieces[..k].iter().map(|(_, l)| *l as usize).sum();
                Ok(before + (pieces[k].1 as usize).saturating_sub(residue as usize))
            }
            trb::STALL => Err(Error::Stall),
            code => {
                let _ = self.recover(id, dci);
                Err(Error::Transfer(code))
            }
        }
    }

    /// Points an endpoint's ring past everything queued so far.
    fn skip_to_enqueue(&mut self, id: u8, dci: u8) -> Result<(), Error> {
        let (ptr, cycle) = self.slot(id)?.ring(dci)?.ring.dequeue_pointer();
        self.command(Trb::set_tr_dequeue(id, dci, ptr, cycle)).map(|_| ())
    }

    /// After a stall or error halts an endpoint: Reset Endpoint, then move
    /// the ring past the failed TD (§4.6.8).
    fn recover(&mut self, id: u8, dci: u8) -> Result<(), Error> {
        match self.command(Trb::reset_endpoint(id, dci)) {
            // Context State Error: it wasn't halted.
            Ok(_) | Err(Error::Command(19)) => {}
            Err(e) => return Err(e),
        }
        self.skip_to_enqueue(id, dci)
    }

    /// Clears a halted bulk endpoint on both ends: the controller's state
    /// and the device's (CLEAR_FEATURE ENDPOINT_HALT).
    pub fn clear_halt(&mut self, id: u8, dci: u8) -> Result<(), Error> {
        self.recover(id, dci)?;
        let address = (dci / 2) | if dci % 2 == 1 { 0x80 } else { 0 };
        self.control_out(id, Setup::clear_halt(address))
    }

    #[allow(dead_code)]
    pub fn slot_speed(&self, id: u8) -> Option<u8> {
        self.slots.iter().find(|s| s.id == id).map(|s| s.speed)
    }
}

trait WithSlot {
    fn with_slot_dci(self, slot: u8, dci: u8) -> Trb;
}

impl WithSlot for Trb {
    fn with_slot_dci(self, slot: u8, dci: u8) -> Trb {
        Trb { control: self.control | (dci as u32) << 16 | (slot as u32) << 24, ..self }
    }
}
