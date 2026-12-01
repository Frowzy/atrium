//! usbd: the xHCI host controller driver, written from the eXtensible Host
//! Controller Interface 1.2 specification, with the two USB functions Atrium
//! needs first: boot-protocol keyboards (keys go to inputd, which keeps the
//! consent chord and secure mode) and Bulk-Only mass storage (blocks go to
//! mediad, which parses the FAT volume in its own process).
//!
//! One interrupter, MSI-X; commands and transfers are issued one at a time
//! and their completions picked out of the event ring, with any other events
//! (keyboard reports, ports changing) set aside and handled after.
#![no_std]
#![no_main]

extern crate alloc;

mod xhci;

use alloc::string::String;
use alloc::vec::Vec;
use rt::proto::{Reader, Writer, input, usb as msg};
use rt::{Bootstrap, DmaBuffer, Handle, println};
use usb::bot::{self, Command, Status};
use usb::desc::{self, Transfer};
use usb::hid::Keyboard;
use usb::setup::{self, Setup};
use usb::trb::Event;
use xhci::{Error, Xhci};

rt::entry!(main);

/// A configured device and what it is.
struct Device {
    slot: u8,
    port: u8,
    name: String,
    kind: Kind,
}

enum Kind {
    /// `trusted`: there at startup, so its consent chord counts.
    Keyboard { dci: u8, packet: u16, state: Keyboard, buf: DmaBuffer, trusted: bool },
    Storage(Storage),
    Other,
}

struct Storage {
    interface: u8,
    bulk_in: u8,
    bulk_out: u8,
    lun: u8,
    tag: u32,
    blocks: u64,
    block_size: u32,
    serial: String,
    /// CBW, CSW and the data phase.
    io: DmaBuffer,
}

const IO_SMALL: usize = 4096; // CBW at 0, CSW at 512
const IO_BYTES: usize = IO_SMALL + msg::MAX_IO;

fn main(mut boot: Bootstrap) {
    let dev = boot.take("device").expect("no xHCI controller");
    let keys = boot.take("keys");
    let media = boot.take("media");
    let blocks = boot.take("blocks");
    let hc = match Xhci::open(dev) {
        Ok(h) => h,
        Err(e) => {
            println!("usbd: controller setup failed: {e:?}");
            return;
        }
    };
    let mut usbd = Usbd { hc, devices: Vec::new(), keys, media, started: rt::now_us() };
    for port in 1..=usbd.hc.ports {
        if usbd.hc.connected(port) {
            usbd.attach(port);
        }
    }
    let waits: Vec<Handle> = core::iter::once(usbd.hc.irq).chain(blocks).collect();
    loop {
        usbd.handle_events();
        let Ok(which) = rt::wait(&waits, None) else { return };
        if which == 0 {
            let _ = rt::irq_ack(usbd.hc.irq);
            usbd.hc.drain();
        } else {
            while let Ok((data, _)) = rt::try_recv(waits[1]) {
                let reply = usbd.block_request(&data);
                let _ = rt::send(waits[1], &reply, &[]);
            }
        }
    }
}

struct Usbd {
    hc: Xhci,
    devices: Vec<Device>,
    keys: Option<Handle>,
    media: Option<Handle>,
    started: u64,
}

/// Keyboards that appear this soon after usbd starts count as "there at
/// startup" (some take a moment to train their link).
const STARTUP_WINDOW_US: u64 = 3_000_000;

impl Usbd {
    /// Handles the events set aside while waiting for other things.
    fn handle_events(&mut self) {
        loop {
            self.hc.drain();
            let Some(ev) = self.hc.pending.pop_front() else { return };
            match ev {
                Event::Port { port } => {
                    let connected = self.hc.connected(port);
                    self.hc.clear_port_changes(port);
                    let present = self.devices.iter().any(|d| d.port == port);
                    if connected && !present {
                        self.attach(port);
                    } else if !connected && present {
                        self.detach(port);
                    }
                }
                Event::Transfer { slot, dci, code, residue, .. } => self.on_transfer(slot, dci, code, residue),
                _ => {}
            }
        }
    }

    /// A keyboard report arrived: pass the keys on and ask for the next one.
    fn on_transfer(&mut self, slot: u8, dci: u8, code: u8, residue: u32) {
        let Some(d) = self.devices.iter_mut().find(|d| d.slot == slot) else { return };
        let Kind::Keyboard { dci: kdci, packet, state, buf, trusted } = &mut d.kind else { return };
        if *kdci != dci {
            return;
        }
        if code == usb::trb::SUCCESS || code == usb::trb::SHORT_PACKET {
            let n = (*packet as usize).saturating_sub(residue as usize).min(8);
            let report: Vec<u8> = buf.slice()[..n].to_vec();
            let mut events = Vec::new();
            state.report(&report, &mut events);
            if let Some(k) = self.keys {
                for (code, pressed) in events {
                    let m = Writer::new(input::KEY).u32(input::CODE, code as u32).u32(input::PRESSED, pressed as u32).u8(input::TRUSTED, *trusted as u8).finish();
                    let _ = rt::send(k, &m, &[]);
                }
            }
        }
        let (phys, len) = (buf.phys, *packet as u32);
        if let Err(e) = self.hc.queue_in(slot, dci, phys, len) {
            println!("usbd: keyboard on slot {slot}: cannot re-arm: {e:?}");
        }
    }

    fn attach(&mut self, port: u8) {
        match self.configure(port) {
            Ok(d) => {
                println!("usbd: port {port}: {}", d.name);
                if let Kind::Storage(s) = &d.kind {
                    if let Some(m) = self.media {
                        let w = Writer::new(msg::ATTACHED)
                            .str(msg::SERIAL, &s.serial)
                            .str(msg::LABEL, &d.name)
                            .u64(msg::SECTORS, s.blocks)
                            .u32(msg::BLOCK, s.block_size)
                            .finish();
                        let _ = rt::send(m, &w, &[]);
                    }
                }
                self.devices.push(d);
            }
            Err(e) => println!("usbd: port {port}: device not usable: {e:?}"),
        }
    }

    fn detach(&mut self, port: u8) {
        let Some(i) = self.devices.iter().position(|d| d.port == port) else { return };
        let mut d = self.devices.remove(i);
        println!("usbd: port {port}: {} removed", d.name);
        match &mut d.kind {
            Kind::Keyboard { state, .. } => {
                let mut events = Vec::new();
                state.release_all(&mut events);
                if let Some(k) = self.keys {
                    for (code, _) in events {
                        let m = Writer::new(input::KEY).u32(input::CODE, code as u32).u32(input::PRESSED, 0).finish();
                        let _ = rt::send(k, &m, &[]);
                    }
                }
            }
            Kind::Storage(s) => {
                if let Some(m) = self.media {
                    let _ = rt::send(m, &Writer::new(msg::DETACHED).str(msg::SERIAL, &s.serial).finish(), &[]);
                }
            }
            Kind::Other => {}
        }
        self.hc.disable_slot(d.slot);
    }

    /// Enumerates the device on `port`: reset, address, descriptors,
    /// configuration, then the class driver's own setup.
    fn configure(&mut self, port: u8) -> Result<Device, Error> {
        let (slot, speed) = self.hc.address_device(port)?;
        let result = self.configure_slot(port, slot, speed);
        if result.is_err() {
            self.hc.disable_slot(slot);
        }
        result
    }

    fn configure_slot(&mut self, port: u8, slot: u8, speed: u8) -> Result<Device, Error> {
        let hc = &mut self.hc;
        // The first 8 bytes say how big the control endpoint's packets are.
        let head = hc.control_in(slot, Setup::get_descriptor(setup::DESC_DEVICE, 0, 0, 8))?;
        let first = desc::device(&head).ok_or(Error::Descriptor)?;
        hc.set_max_packet0(slot, usb::ctx::max_packet0_from_descriptor(speed, first.max_packet0))?;
        let d = desc::device(&hc.control_in(slot, Setup::get_descriptor(setup::DESC_DEVICE, 0, 0, 18))?).ok_or(Error::Descriptor)?;
        let short = hc.control_in(slot, Setup::get_descriptor(setup::DESC_CONFIG, 0, 0, 9))?;
        let total = desc::config(&short).ok_or(Error::Descriptor)?.total_length.max(9);
        let cfg = desc::config(&hc.control_in(slot, Setup::get_descriptor(setup::DESC_CONFIG, 0, 0, total))?).ok_or(Error::Descriptor)?;
        let lang = hc.control_in(slot, Setup::get_descriptor(setup::DESC_STRING, 0, 0, 255)).ok().and_then(|b| desc::first_language(&b));
        let text = |hc: &mut Xhci, index: u8| -> Option<String> {
            let lang = lang?;
            if index == 0 {
                return None;
            }
            desc::string(&hc.control_in(slot, Setup::get_descriptor(setup::DESC_STRING, index, lang, 255)).ok()?)
        };
        let product = text(hc, d.product_index).unwrap_or_default();
        let serial = text(hc, d.serial_index).unwrap_or_default();
        let mut name = alloc::format!("{} device {:04x}:{:04x}", usb::ctx::speed_name(speed), d.vendor, d.product);
        if !product.is_empty() {
            name = alloc::format!("{name} “{product}”");
        }

        let keyboard = cfg.interfaces.iter().find(|i| i.class == desc::CLASS_HID && i.subclass == 1 && i.protocol == 1);
        let storage = cfg
            .interfaces
            .iter()
            .find(|i| i.class == desc::CLASS_MASS_STORAGE && i.subclass == bot::SUBCLASS_SCSI && i.protocol == bot::PROTOCOL_BULK_ONLY);
        if cfg.interfaces.iter().any(|i| i.class == desc::CLASS_HUB) || d.class == desc::CLASS_HUB {
            return Ok(Device { slot, port, name: alloc::format!("{name}: a hub (not supported yet)"), kind: Kind::Other });
        }
        if let Some(i) = keyboard {
            let ep = *i.endpoints.iter().find(|e| e.is_in() && e.transfer == Transfer::Interrupt).ok_or(Error::Descriptor)?;
            hc.control_out(slot, Setup::set_configuration(cfg.value))?;
            hc.configure_endpoints(slot, speed, &[ep])?;
            // Boot protocol: fixed 8-byte reports, whatever the report descriptor says.
            hc.control_out(slot, Setup::hid_set_protocol(i.number, 0))?;
            let _ = hc.control_out(slot, Setup::hid_set_idle(i.number)); // optional for keyboards
            let buf = DmaBuffer::new(4096).map_err(|_| Error::NoMemory)?;
            let packet = ep.max_packet.clamp(8, 64);
            hc.queue_in(slot, ep.dci(), buf.phys, packet as u32)?;
            let trusted = rt::now_us() - self.started < STARTUP_WINDOW_US;
            let note = if trusted { "" } else { " (plugged in after startup: it can type, not approve)" };
            return Ok(Device {
                slot,
                port,
                name: alloc::format!("{name} → keyboard{note}"),
                kind: Kind::Keyboard { dci: ep.dci(), packet, state: Keyboard::default(), buf, trusted },
            });
        }
        if let Some(i) = storage {
            let bin = *i.endpoints.iter().find(|e| e.is_in() && e.transfer == Transfer::Bulk).ok_or(Error::Descriptor)?;
            let bout = *i.endpoints.iter().find(|e| !e.is_in() && e.transfer == Transfer::Bulk).ok_or(Error::Descriptor)?;
            hc.control_out(slot, Setup::set_configuration(cfg.value))?;
            hc.configure_endpoints(slot, speed, &[bin, bout])?;
            let io = DmaBuffer::new(IO_BYTES).map_err(|_| Error::NoMemory)?;
            let mut s = Storage { interface: i.number, bulk_in: bin.dci(), bulk_out: bout.dci(), lun: 0, tag: 0, blocks: 0, block_size: 0, serial, io };
            // GET_MAX_LUN may stall on single-LUN devices; LUN 0 is used either way.
            let _ = hc.control_in(slot, Setup::bot_get_max_lun(s.interface));
            let label = s.start(hc, slot)?;
            if s.serial.is_empty() {
                s.serial = alloc::format!("usb-{port}");
            }
            let size = s.blocks * s.block_size as u64;
            let label = if label.is_empty() { product } else { label };
            name = alloc::format!("{name} → mass storage “{label}”, {} MiB", size >> 20);
            if s.block_size != 512 {
                return Err(Error::BlockSize(s.block_size));
            }
            return Ok(Device { slot, port, name, kind: Kind::Storage(s) });
        }
        Ok(Device { slot, port, name: alloc::format!("{name} (no driver for it yet)"), kind: Kind::Other })
    }

    /// One block request from mediad; returns the reply.
    fn block_request(&mut self, data: &[u8]) -> Vec<u8> {
        let Some(r) = Reader::new(data) else { return Writer::new(msg::DONE).str(msg::ERROR, "bad request").finish() };
        let req = r.u32(msg::REQ).unwrap_or(0);
        let err = |e: &str| Writer::new(msg::DONE).u32(msg::REQ, req).str(msg::ERROR, e).finish();
        let Some(d) = self.devices.iter_mut().find(|d| matches!(d.kind, Kind::Storage(_))) else { return err("no USB storage attached") };
        let slot = d.slot;
        let Kind::Storage(s) = &mut d.kind else { unreachable!() };
        let hc = &mut self.hc;
        let result = match r.kind {
            msg::READ => {
                let sector = r.u64(msg::SECTOR).unwrap_or(0);
                let count = r.u32(msg::COUNT).unwrap_or(0) as usize;
                s.read(hc, slot, sector, count).map(|bytes| Writer::new(msg::DATA).u32(msg::REQ, req).bytes(msg::DATA_FIELD, &bytes).finish())
            }
            msg::WRITE => {
                let sector = r.u64(msg::SECTOR).unwrap_or(0);
                s.write(hc, slot, sector, r.get(msg::DATA_FIELD).unwrap_or(&[])).map(|_| Writer::new(msg::DONE).u32(msg::REQ, req).finish())
            }
            msg::FLUSH => s.scsi(hc, slot, Command::synchronize_cache(), None).map(|_| Writer::new(msg::DONE).u32(msg::REQ, req).finish()),
            _ => Err(Error::Unsupported),
        };
        // Set-aside keyboard reports and port changes are handled next time round.
        result.unwrap_or_else(|e| err(&alloc::format!("{e:?}")))
    }
}

impl Storage {
    /// Brings the medium up: INQUIRY, wait until ready, READ CAPACITY.
    /// Returns the vendor and product from INQUIRY.
    fn start(&mut self, hc: &mut Xhci, slot: u8) -> Result<String, Error> {
        let inq = self.scsi(hc, slot, Command::inquiry(), None)?;
        let label = bot::inquiry(&inq).map(|(v, p)| alloc::format!("{v} {p}").trim().into()).unwrap_or_default();
        let start = rt::now_us();
        loop {
            match self.scsi(hc, slot, Command::test_unit_ready(), None) {
                Ok(_) => break,
                Err(Error::Scsi) if rt::now_us() - start < 5_000_000 => {
                    // Usually "becoming ready" or "medium changed": ask why, then retry.
                    let _ = self.scsi(hc, slot, Command::request_sense(), None);
                    rt::sleep_us(50_000);
                }
                Err(e) => return Err(e),
            }
        }
        let cap = self.scsi(hc, slot, Command::read_capacity(), None)?;
        let (blocks, size) = bot::capacity(&cap).ok_or(Error::Scsi)?;
        self.blocks = blocks;
        self.block_size = size;
        Ok(label)
    }

    fn read(&mut self, hc: &mut Xhci, slot: u8, sector: u64, count: usize) -> Result<Vec<u8>, Error> {
        if count == 0 || count * 512 > msg::MAX_IO || sector + count as u64 > self.blocks || sector > u32::MAX as u64 {
            return Err(Error::Range);
        }
        self.scsi(hc, slot, Command::read10(sector as u32, count as u16, self.block_size), None)
    }

    fn write(&mut self, hc: &mut Xhci, slot: u8, sector: u64, data: &[u8]) -> Result<(), Error> {
        let count = data.len() / 512;
        if count == 0 || data.len() % 512 != 0 || data.len() > msg::MAX_IO || sector + count as u64 > self.blocks || sector > u32::MAX as u64 {
            return Err(Error::Range);
        }
        self.scsi(hc, slot, Command::write10(sector as u32, count as u16, self.block_size), Some(data)).map(|_| ())
    }

    /// One SCSI command over Bulk-Only Transport: CBW, data, CSW. A stall
    /// in the data phase is cleared and the CSW still read; a broken CSW or
    /// phase error resets the device (BOT §5.3.4).
    fn scsi(&mut self, hc: &mut Xhci, slot: u8, cmd: Command, out: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        self.tag = self.tag.wrapping_add(1);
        let tag = self.tag;
        let io = self.io.slice();
        io[..bot::CBW_LEN].copy_from_slice(&cmd.cbw(tag, self.lun));
        hc.bulk(slot, self.bulk_out, self.io.phys, bot::CBW_LEN as u32)?;
        let data_phys = self.io.phys + IO_SMALL as u64;
        let mut got = 0usize;
        if cmd.data > 0 {
            if let Some(src) = out {
                io[IO_SMALL..IO_SMALL + src.len()].copy_from_slice(src);
            }
            let dci = if cmd.data_in { self.bulk_in } else { self.bulk_out };
            match hc.bulk(slot, dci, data_phys, cmd.data) {
                Ok(n) => got = n,
                Err(Error::Stall) => hc.clear_halt(slot, dci)?,
                Err(e) => return Err(e),
            }
        }
        let csw_phys = self.io.phys + 512;
        let csw = match hc.bulk(slot, self.bulk_in, csw_phys, bot::CSW_LEN as u32) {
            Err(Error::Stall) => {
                hc.clear_halt(slot, self.bulk_in)?;
                hc.bulk(slot, self.bulk_in, csw_phys, bot::CSW_LEN as u32).map(|_| bot::csw(&io[512..512 + bot::CSW_LEN]))?
            }
            r => r.map(|_| bot::csw(&io[512..512 + bot::CSW_LEN]))?,
        };
        match csw {
            Some(c) if c.tag == tag && c.status == Status::Passed => Ok(io[IO_SMALL..IO_SMALL + got].to_vec()),
            Some(c) if c.tag == tag && c.status == Status::Failed => Err(Error::Scsi),
            _ => {
                self.reset(hc, slot);
                Err(Error::Protocol)
            }
        }
    }

    /// Reset recovery: Bulk-Only Mass Storage Reset, then clear both halts.
    fn reset(&mut self, hc: &mut Xhci, slot: u8) {
        let _ = hc.control_out(slot, Setup::bot_reset(self.interface));
        let _ = hc.clear_halt(slot, self.bulk_in);
        let _ = hc.clear_halt(slot, self.bulk_out);
    }
}
