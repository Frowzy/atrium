//! inputd: the keyboard server. Drives virtio-input and PS/2 (i8042)
//! keyboards and takes keys from USB keyboards (via usbd); turns them into
//! key and text events for the conductor (US layout for now).
#![no_std]
#![no_main]

extern crate alloc;

mod ps2;

use alloc::vec::Vec;
use rt::proto::{Reader, Writer, input};
use rt::{Bootstrap, DmaBuffer, Handle, println};
use virtio::{Buf, Device};

rt::entry!(main);

const EV_KEY: u16 = 1;
const EVENT_SIZE: usize = 8;
const BUFFERS: usize = 64;

fn main(mut boot: Bootstrap) {
    // A virtio keyboard (QEMU) and/or USB keyboards (keys from usbd).
    let dev = boot.take("device");
    let usb = boot.take("usb");
    let events = boot.take("events").expect("no events channel");
    let chord = boot.take("chord");
    // A PS/2 controller: a laptop's built-in keyboard.
    let ps2 = match (boot.take("ps2.data"), boot.take("ps2.cmd"), boot.take("ps2.irq")) {
        (Some(d), Some(c), Some(i)) => match ps2::Ps2::open(d, c, i) {
            Ok(p) => {
                println!("inputd: PS/2 keyboard ready");
                Some(p)
            }
            Err(e) => {
                println!("inputd: no PS/2 keyboard ({e})");
                None
            }
        },
        _ => None,
    };
    if let Err(e) = run(dev, usb, ps2, events, chord) {
        println!("inputd: device setup failed: {e:?}");
    }
}

/// Keyboard state, and where keys go. Every keyboard, whatever its bus,
/// comes through here, so the consent chord and secure mode have one home.
struct Keys {
    shift: bool,
    caps: bool,
    ctrl: bool,
    alt: bool,
    /// Set while the Enter of a consent chord is down, so its release is swallowed too.
    chord_enter: bool,
    /// While a passphrase is typed (the broker says so), every key goes to
    /// the broker on the chord channel, and none to the conductor.
    secure: bool,
    events: Handle,
    chord: Option<Handle>,
}

impl Keys {
    /// `trusted`: the keyboard was there at startup (virtio's always is).
    fn key(&mut self, code: u16, value: u32, trusted: bool) {
        match code {
            input::KEY_LEFTSHIFT | input::KEY_RIGHTSHIFT => self.shift = value != 0,
            input::KEY_LEFTCTRL | 97 => self.ctrl = value != 0,
            56 | 100 => self.alt = value != 0,
            58 if value == 1 => self.caps = !self.caps,
            _ => {}
        }
        // The consent chord, Ctrl+Alt+Enter, goes to the broker only.
        if code == input::KEY_ENTER && ((self.ctrl && self.alt && value != 0) || self.chord_enter) {
            if value == 1 {
                if let Some(c) = self.chord {
                    if trusted {
                        let _ = rt::send(c, &Writer::new(input::CHORD).finish(), &[]);
                        println!("inputd: consent chord → broker");
                    } else {
                        let _ = rt::send(c, &Writer::new(input::CHORD_REFUSED).finish(), &[]);
                        println!("inputd: consent chord from a keyboard plugged in after startup: refused");
                    }
                }
            }
            self.chord_enter = value != 0;
            return;
        }
        let to = match (self.secure, self.chord) {
            (true, Some(c)) => c,
            _ => self.events,
        };
        let msg = Writer::new(input::KEY).u32(input::CODE, code as u32).u32(input::PRESSED, value).finish();
        let _ = rt::send(to, &msg, &[]);
        if value != 0 && !self.ctrl && !self.alt {
            if let Some(c) = keymap(code, self.shift, self.caps) {
                let mut b = [0u8; 4];
                let msg = Writer::new(input::TEXT).str(input::CHAR, c.encode_utf8(&mut b)).finish();
                let _ = rt::send(to, &msg, &[]);
            }
        }
    }
}

/// USB keyboards don't repeat keys themselves; the host does (HID 1.11 §7.2.4).
const REPEAT_DELAY_US: u64 = 500_000;
const REPEAT_EVERY_US: u64 = 33_000;

/// Keys that repeat while held: not Enter, Esc, Tab, modifiers or locks.
fn repeats(code: u16) -> bool {
    !matches!(code, 1 | 15 | 28 | 29 | 42 | 54 | 56 | 58 | 69 | 70 | 96 | 97 | 100 | 125 | 126)
}

struct Virtio {
    device: Device,
    irq: Handle,
    queue: virtio::Queue,
    buffers: DmaBuffer,
    slots: usize,
    heads: Vec<usize>,
}

fn open_virtio(dev: Handle) -> rt::Result<Virtio> {
    let device = Device::open(dev)?;
    device.negotiate(0)?;
    let irq = rt::pci::irq(dev, 0)?;
    let mut queue = device.setup_queue(0, BUFFERS as u16, 0)?;
    let buffers = DmaBuffer::new(BUFFERS * EVENT_SIZE)?;
    let slots = (queue.size as usize).min(BUFFERS);
    for i in 0..slots {
        let b = Buf { phys: buffers.phys + (i * EVENT_SIZE) as u64, len: EVENT_SIZE as u32, device_writes: true };
        queue.push(&[b]);
    }
    device.driver_ok();
    queue.notify();
    println!("inputd: keyboard ready ({slots} event buffers)");
    let mut heads = alloc::vec![usize::MAX; queue.size as usize];
    // Descriptor ids were handed out in order: id -> buffer slot.
    for (slot, h) in heads.iter_mut().enumerate().take(slots) {
        *h = slot;
    }
    Ok(Virtio { device, irq, queue, buffers, slots, heads })
}

impl Virtio {
    fn service(&mut self, keys: &mut Keys) -> rt::Result<()> {
        rt::irq_ack(self.irq)?;
        self.device.isr();
        while let Some((id, _len)) = self.queue.pop_used() {
            let slot = self.heads.get(id as usize).copied().unwrap_or(0).min(self.slots - 1);
            let off = slot * EVENT_SIZE;
            let ev = &self.buffers.slice()[off..off + EVENT_SIZE];
            let kind = u16::from_le_bytes([ev[0], ev[1]]);
            let code = u16::from_le_bytes([ev[2], ev[3]]);
            let value = u32::from_le_bytes([ev[4], ev[5], ev[6], ev[7]]);
            if kind == EV_KEY {
                keys.key(code, value, true);
            }
            // Give the buffer back to the device.
            let b = Buf { phys: self.buffers.phys + off as u64, len: EVENT_SIZE as u32, device_writes: true };
            if let Some(new_id) = self.queue.push(&[b]) {
                if let Some(h) = self.heads.get_mut(new_id as usize) {
                    *h = slot;
                }
            }
        }
        self.queue.notify();
        Ok(())
    }
}

fn run(dev: Option<Handle>, usb: Option<Handle>, mut ps2: Option<ps2::Ps2>, events: Handle, chord: Option<Handle>) -> rt::Result<()> {
    let mut virtio = match dev {
        Some(d) => Some(open_virtio(d)?),
        None => None,
    };
    if usb.is_some() {
        println!("inputd: taking keys from USB keyboards");
    }
    let mut keys = Keys { shift: false, caps: false, ctrl: false, alt: false, chord_enter: false, secure: false, events, chord };
    let mut waits: Vec<Handle> = Vec::new();
    let mut slot = |h: Option<Handle>| {
        h.map(|h| {
            waits.push(h);
            waits.len() - 1
        })
    };
    let irq_at = slot(virtio.as_ref().map(|v| v.irq));
    let chord_at = slot(chord);
    let usb_at = slot(usb);
    let ps2_at = slot(ps2.as_ref().map(|p| p.irq));
    // The USB key being held, whether its keyboard is trusted, and when it next repeats.
    let mut held: Option<(u16, bool, u64)> = None;
    loop {
        let timeout = held.map(|(_, _, at)| at.saturating_sub(rt::now_us()).max(1));
        let which = match rt::wait(&waits, timeout) {
            Ok(i) => Some(i),
            Err(rt::Error::TimedOut) => None,
            Err(e) => return Err(e),
        };
        if which.is_some() && which == chord_at {
            while let Ok((data, _)) = rt::try_recv(waits[which.unwrap()]) {
                if let Some(r) = Reader::new(&data).filter(|r| r.kind == input::SECURE) {
                    keys.secure = r.u8(input::FLAG).unwrap_or(0) != 0;
                    println!("inputd: secure input {}", if keys.secure { "on (keys go to the broker)" } else { "off" });
                }
            }
        }
        if which.is_some() && which == irq_at {
            if let Some(v) = virtio.as_mut() {
                v.service(&mut keys)?;
            }
        }
        // A built-in keyboard: trusted, and it repeats keys itself.
        if which.is_some() && which == ps2_at {
            if let Some(p) = ps2.as_mut() {
                p.service(|code, value| keys.key(code, value, true))?;
            }
        }
        // USB keys: always drained first, so a release that has arrived
        // stops the repeat before it fires.
        if let Some(i) = usb_at {
            while let Ok((data, _)) = rt::try_recv(waits[i]) {
                let Some(r) = Reader::new(&data).filter(|r| r.kind == input::KEY) else { continue };
                let code = r.u32(input::CODE).unwrap_or(0) as u16;
                let value = r.u32(input::PRESSED).unwrap_or(0);
                let trusted = r.u8(input::TRUSTED).unwrap_or(0) != 0;
                keys.key(code, value, trusted);
                if value == 1 && repeats(code) {
                    held = Some((code, trusted, rt::now_us() + REPEAT_DELAY_US));
                } else if value == 0 && held.is_some_and(|(c, _, _)| c == code) {
                    held = None;
                }
            }
        }
        if let Some((code, trusted, at)) = held {
            if rt::now_us() >= at {
                keys.key(code, 2, trusted);
                held = Some((code, trusted, at + REPEAT_EVERY_US));
            }
        }
    }
}

/// US keyboard layout for Linux key codes.
fn keymap(code: u16, shift: bool, caps: bool) -> Option<char> {
    const ROWS: [(u16, &str, &str); 4] = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (44, "zxcvbnm,./", "ZXCVBNM<>?"),
    ];
    if code == 57 {
        return Some(' ');
    }
    if code == 43 {
        return Some(if shift { '|' } else { '\\' });
    }
    for (start, plain, shifted) in ROWS {
        let n = plain.chars().count() as u16;
        if (start..start + n).contains(&code) {
            let i = (code - start) as usize;
            let p = plain.chars().nth(i)?;
            let s = shifted.chars().nth(i)?;
            let upper = if p.is_ascii_alphabetic() { shift ^ caps } else { shift };
            return Some(if upper { s } else { p });
        }
    }
    None
}
