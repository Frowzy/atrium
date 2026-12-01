//! inputd: the virtio-input keyboard driver. Turns device events into key
//! and text events for the conductor (US layout in M0).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use rt::proto::{Reader, Writer, input};
use rt::{Bootstrap, DmaBuffer, Handle, println};
use virtio::{Buf, Device};

rt::entry!(main);

const EV_KEY: u16 = 1;
const EVENT_SIZE: usize = 8;
const BUFFERS: usize = 64;

fn main(mut boot: Bootstrap) {
    let dev = boot.take("device").expect("no device capability");
    let events = boot.take("events").expect("no events channel");
    let chord = boot.take("chord");
    if let Err(e) = run(dev, events, chord) {
        println!("inputd: device setup failed: {e:?}");
    }
}

fn run(dev: Handle, events: Handle, chord: Option<Handle>) -> rt::Result<()> {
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

    let mut shift = false;
    let mut caps = false;
    let (mut ctrl, mut alt) = (false, false);
    // Set while the Enter of a consent chord is down, so its release is swallowed too.
    let mut chord_enter = false;
    let mut heads = alloc::vec![usize::MAX; queue.size as usize];
    // Descriptor ids were handed out in order: id -> buffer slot.
    for (slot, h) in heads.iter_mut().enumerate().take(slots) {
        *h = slot;
    }
    // While a passphrase is typed (the broker says so), every key goes to the
    // broker on the chord channel, and none to the conductor.
    let mut secure = false;
    let waits: Vec<Handle> = core::iter::once(irq).chain(chord).collect();
    loop {
        let which = rt::wait(&waits, None)?;
        if which == 1 {
            while let Ok((data, _)) = rt::try_recv(waits[1]) {
                if let Some(r) = Reader::new(&data).filter(|r| r.kind == input::SECURE) {
                    secure = r.u8(input::FLAG).unwrap_or(0) != 0;
                    println!("inputd: secure input {}", if secure { "on (keys go to the broker)" } else { "off" });
                }
            }
            continue;
        }
        rt::irq_ack(irq)?;
        device.isr();
        while let Some((id, _len)) = queue.pop_used() {
            let slot = heads.get(id as usize).copied().unwrap_or(0).min(slots - 1);
            let off = slot * EVENT_SIZE;
            let ev = &buffers.slice()[off..off + EVENT_SIZE];
            let kind = u16::from_le_bytes([ev[0], ev[1]]);
            let code = u16::from_le_bytes([ev[2], ev[3]]);
            let value = u32::from_le_bytes([ev[4], ev[5], ev[6], ev[7]]);
            if kind == EV_KEY {
                match code {
                    input::KEY_LEFTSHIFT | input::KEY_RIGHTSHIFT => shift = value != 0,
                    input::KEY_LEFTCTRL | 97 => ctrl = value != 0,
                    56 | 100 => alt = value != 0,
                    58 if value == 1 => caps = !caps,
                    _ => {}
                }
                // The consent chord, Ctrl+Alt+Enter, goes to the broker only.
                if code == input::KEY_ENTER && ((ctrl && alt && value != 0) || chord_enter) {
                    if value == 1 {
                        if let Some(c) = chord {
                            let _ = rt::send(c, &Writer::new(input::CHORD).finish(), &[]);
                            println!("inputd: consent chord → broker");
                        }
                    }
                    chord_enter = value != 0;
                } else {
                    let to = match (secure, chord) {
                        (true, Some(c)) => c,
                        _ => events,
                    };
                    let msg = Writer::new(input::KEY).u32(input::CODE, code as u32).u32(input::PRESSED, value).finish();
                    let _ = rt::send(to, &msg, &[]);
                    if value != 0 && !ctrl && !alt {
                        if let Some(c) = keymap(code, shift, caps) {
                            let mut b = [0u8; 4];
                            let msg = Writer::new(input::TEXT).str(input::CHAR, c.encode_utf8(&mut b)).finish();
                            let _ = rt::send(to, &msg, &[]);
                        }
                    }
                }
            }
            // Give the buffer back to the device.
            let b = Buf { phys: buffers.phys + off as u64, len: EVENT_SIZE as u32, device_writes: true };
            if let Some(new_id) = queue.push(&[b]) {
                if let Some(h) = heads.get_mut(new_id as usize) {
                    *h = slot;
                }
            }
        }
        queue.notify();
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
