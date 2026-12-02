//! netd: the network card driver (virtio-net in QEMU, or an Intel igb-family
//! card: 82576, I210, I225/I226) plus Atrium's TCP/IP stack, offering name
//! resolution and TCP sockets to one client (the conductor) over a channel.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use net::{Event, Stack, format_ip};
use rt::proto::{Reader, Writer, net as msg};
use rt::{Bootstrap, DmaBuffer, Error, Handle, println};
use virtio::{Buf, Device, Queue};

rt::entry!(main);

const F_MAC: u64 = 1 << 5;
const HDR: usize = 12; // virtio_net_hdr with VERSION_1
const SLOT: usize = 2048;
const RX_SLOTS: usize = 128;
const TX_SLOTS: usize = 128;

/// The card under the stack.
enum Card {
    Virtio(Nic),
    Igb(igb::Igb, VecDeque<Vec<u8>>),
}

impl Card {
    fn irq(&self) -> Handle {
        match self {
            Card::Virtio(n) => n.irq,
            Card::Igb(i, _) => i.irq,
        }
    }
    fn send(&mut self, frame: Vec<u8>) {
        match self {
            Card::Virtio(n) => n.send(frame),
            Card::Igb(i, backlog) => {
                if !backlog.is_empty() || !i.send(&frame) {
                    backlog.push_back(frame);
                }
            }
        }
    }
    fn kick(&mut self) {
        if let Card::Virtio(n) = self {
            n.tx.notify();
        }
    }
    /// After an interrupt (or a timeout): every received frame to the
    /// stack, then whatever was waiting to be sent.
    fn service(&mut self, stack: &mut Stack) -> rt::Result<()> {
        match self {
            Card::Virtio(nic) => {
                nic.device.isr();
                let mut reposted = false;
                while let Some((id, len)) = nic.rx.pop_used() {
                    let slot = nic.rx_slot_of[id as usize];
                    let len = (len as usize).min(SLOT);
                    if len > HDR {
                        let frame = nic.rx_mem.slice()[slot * SLOT + HDR..slot * SLOT + len].to_vec();
                        stack.on_frame(&frame, now_ms());
                    }
                    nic.post_rx(slot);
                    reposted = true;
                }
                if reposted {
                    nic.rx.notify();
                }
                nic.flush_backlog();
                nic.tx.notify();
            }
            Card::Igb(i, backlog) => {
                i.ack();
                i.receive(|f| stack.on_frame(f, now_ms()));
                while let Some(f) = backlog.front() {
                    if !i.send(f) {
                        break;
                    }
                    backlog.pop_front();
                }
            }
        }
        Ok(())
    }
}

struct Nic {
    irq: Handle,
    device: Device,
    rx: Queue,
    tx: Queue,
    rx_mem: DmaBuffer,
    tx_mem: DmaBuffer,
    rx_slot_of: Vec<usize>,
    tx_free: Vec<usize>,
    tx_slot_of: Vec<usize>,
    tx_backlog: VecDeque<Vec<u8>>,
}

impl Nic {
    fn post_rx(&mut self, slot: usize) {
        let b = Buf { phys: self.rx_mem.phys + (slot * SLOT) as u64, len: SLOT as u32, device_writes: true };
        if let Some(id) = self.rx.push(&[b]) {
            self.rx_slot_of[id as usize] = slot;
        }
    }

    fn reclaim_tx(&mut self) {
        while let Some((id, _)) = self.tx.pop_used() {
            self.tx_free.push(self.tx_slot_of[id as usize]);
        }
    }

    fn send(&mut self, frame: Vec<u8>) {
        self.reclaim_tx();
        if frame.len() + HDR > SLOT {
            return;
        }
        let Some(slot) = self.tx_free.pop() else {
            self.tx_backlog.push_back(frame);
            return;
        };
        let buf = &mut self.tx_mem.slice()[slot * SLOT..slot * SLOT + HDR + frame.len()];
        buf[..HDR].fill(0);
        buf[HDR..].copy_from_slice(&frame);
        let b = Buf { phys: self.tx_mem.phys + (slot * SLOT) as u64, len: (HDR + frame.len()) as u32, device_writes: false };
        match self.tx.push(&[b]) {
            Some(id) => self.tx_slot_of[id as usize] = slot,
            None => {
                self.tx_free.push(slot);
                self.tx_backlog.push_back(frame);
            }
        }
    }

    fn flush_backlog(&mut self) {
        while let Some(f) = self.tx_backlog.pop_front() {
            self.reclaim_tx();
            if self.tx_free.is_empty() {
                self.tx_backlog.push_front(f);
                return;
            }
            self.send(f);
        }
    }
}

fn now_ms() -> u64 {
    rt::now_us() / 1000
}

fn main(mut boot: Bootstrap) {
    let dev = boot.take("device").expect("no network device");
    let client = boot.take("sockets").expect("no sockets channel");
    if let Err(e) = run(dev, client) {
        println!("netd: stopped: {e:?}");
    }
}

fn run(dev: Handle, client: Handle) -> rt::Result<()> {
    let (vendor, _, _, _) = rt::pci::info(dev)?;
    let (mut card, mac) = if vendor == 0x8086 {
        let nic = match igb::Igb::open(dev) {
            Ok(n) => n,
            Err(e) => {
                println!("netd: Intel network card setup failed: {e:?}");
                return Err(Error::NotSupported);
            }
        };
        let up = nic.wait_link(5_000_000);
        let m = nic.mac;
        println!(
            "netd: Intel {} up{}, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, link {}; starting DHCP",
            nic.name,
            if nic.emulated { "" } else { " (not yet checked against an emulator)" },
            m[0], m[1], m[2], m[3], m[4], m[5],
            if up { alloc::format!("{} Mb/s", nic.speed_mbps()) } else { alloc::string::String::from("down") }
        );
        (Card::Igb(nic, VecDeque::new()), m)
    } else {
        let (nic, mac) = open_virtio(dev)?;
        (Card::Virtio(nic), mac)
    };
    serve(&mut card, mac, client)
}

fn open_virtio(dev: Handle) -> rt::Result<(Nic, [u8; 6])> {
    let device = Device::open(dev)?;
    let features = device.negotiate(F_MAC)?;
    let irq = rt::pci::irq(dev, 0)?;
    let rx = device.setup_queue(0, RX_SLOTS as u16, 0)?;
    let tx = device.setup_queue(1, TX_SLOTS as u16, 0)?;
    let mut mac = [0u8; 6];
    if features & F_MAC != 0 {
        for (i, b) in mac.iter_mut().enumerate() {
            *b = device.config_u8(i);
        }
    } else {
        mac = [0x02, 0x41, 0x54, 0x52, 0x49, 0x4D]; // locally administered
    }
    let mut nic = Nic {
        irq,
        rx_slot_of: alloc::vec![0; rx.size as usize],
        tx_slot_of: alloc::vec![0; tx.size as usize],
        tx_free: (0..TX_SLOTS.min(tx.size as usize)).collect(),
        rx_mem: DmaBuffer::new(RX_SLOTS * SLOT)?,
        tx_mem: DmaBuffer::new(TX_SLOTS * SLOT)?,
        tx_backlog: VecDeque::new(),
        device,
        rx,
        tx,
    };
    for slot in 0..RX_SLOTS.min(nic.rx.size as usize) {
        nic.post_rx(slot);
    }
    nic.device.driver_ok();
    nic.rx.notify();
    println!(
        "netd: virtio-net up, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}; starting DHCP",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    Ok((nic, mac))
}

fn serve(card: &mut Card, mac: [u8; 6], client: Handle) -> rt::Result<()> {
    let irq = card.irq();
    let mut stack = Stack::new(mac, rt::random_u64());
    stack.start_dhcp(now_ms());
    loop {
        // Transmit, then report events.
        let mut sent = false;
        while let Some(f) = stack.take_frame() {
            card.send(f);
            sent = true;
        }
        if sent {
            card.kick();
        }
        while let Some(e) = stack.take_event() {
            report(client, e);
        }
        let timeout = stack.next_deadline().map(|d| d.saturating_sub(now_ms()).max(1) * 1000);
        match rt::wait(&[irq, client], timeout) {
            Ok(0) => {
                rt::irq_ack(irq)?;
                card.service(&mut stack)?;
            }
            Ok(_) => loop {
                match rt::try_recv(client) {
                    Ok((data, _)) => request(&mut stack, client, &data),
                    Err(Error::ShouldWait) => break,
                    Err(e) => return Err(e),
                }
            },
            // A timer ran out: also look at the Intel card, in case an
            // interrupt was missed (cheap: one descriptor read).
            Err(Error::TimedOut) => {
                if matches!(card, Card::Igb(..)) {
                    card.service(&mut stack)?;
                }
            }
            Err(e) => return Err(e),
        }
        stack.poll(now_ms());
    }
}

fn request(stack: &mut Stack, client: Handle, data: &[u8]) {
    let Some(r) = Reader::new(data) else { return };
    let req = r.u32(msg::REQ).unwrap_or(0);
    match r.kind {
        msg::RESOLVE => stack.resolve(req, r.str(msg::HOST).unwrap_or("")),
        msg::CONNECT => {
            let addr = r.get(msg::ADDR).and_then(|a| <[u8; 4]>::try_from(a).ok()).unwrap_or([0; 4]);
            let port = r.u32(msg::PORT).unwrap_or(0) as u16;
            stack.connect(req, addr, port);
        }
        msg::SEND => {
            let sock = r.u32(msg::SOCK).unwrap_or(0);
            if let Err(e) = stack.send(sock, r.get(msg::DATA_FIELD).unwrap_or(&[])) {
                let m = Writer::new(msg::CLOSED).u32(msg::SOCK, sock).str(msg::ERROR, &e).finish();
                let _ = rt::send(client, &m, &[]);
            }
        }
        msg::CLOSE => stack.close(r.u32(msg::SOCK).unwrap_or(0)),
        msg::STATUS => {
            let (addr, text) = match stack.config {
                Some(c) => (c.addr, alloc::format!("{} via {}", format_ip(c.addr), format_ip(c.gateway))),
                None => ([0; 4], alloc::string::String::from("waiting for DHCP")),
            };
            let m = Writer::new(msg::STATUS_REPLY).bytes(msg::ADDR, &addr).str(msg::TEXT, &text).finish();
            let _ = rt::send(client, &m, &[]);
        }
        _ => {}
    }
}

fn report(client: Handle, e: Event) {
    let m = match e {
        Event::LinkUp(c) => {
            println!(
                "netd: DHCP lease {} (gateway {}, DNS {})",
                format_ip(c.addr),
                format_ip(c.gateway),
                format_ip(c.dns)
            );
            let text = alloc::format!("{} via {}", format_ip(c.addr), format_ip(c.gateway));
            Writer::new(msg::LINK_UP).bytes(msg::ADDR, &c.addr).str(msg::TEXT, &text).finish()
        }
        Event::Resolved { req, result: Ok(ip) } => Writer::new(msg::RESOLVED).u32(msg::REQ, req).bytes(msg::ADDR, &ip).finish(),
        Event::Resolved { req, result: Err(e) } => Writer::new(msg::RESOLVED).u32(msg::REQ, req).str(msg::ERROR, &e).finish(),
        Event::Connected { req, sock } => Writer::new(msg::CONNECTED).u32(msg::REQ, req).u32(msg::SOCK, sock).finish(),
        Event::ConnectFailed { req, error } => {
            Writer::new(msg::CONNECTED).u32(msg::REQ, req).str(msg::ERROR, &error).finish()
        }
        Event::Data { sock, data } => {
            for chunk in data.chunks(60 * 1024) {
                let m = Writer::new(msg::DATA).u32(msg::SOCK, sock).bytes(msg::DATA_FIELD, chunk).finish();
                let _ = rt::send(client, &m, &[]);
            }
            return;
        }
        Event::Eof { sock } => Writer::new(msg::CLOSED).u32(msg::SOCK, sock).finish(),
        Event::Closed { sock, error } => {
            let w = Writer::new(msg::CLOSED).u32(msg::SOCK, sock);
            match error {
                Some(e) => w.str(msg::ERROR, &e).finish(),
                None => w.finish(),
            }
        }
        Event::Accepted { .. } => return,
    };
    let _ = rt::send(client, &m, &[]);
}
