//! QEMU fw_cfg (dev builds only): named blobs the developer passes at boot,
//! such as the sandbox's CA bundle or an API key. Never part of the image.

use alloc::string::String;
use alloc::vec::Vec;
use x86::{inb, outw};

const SELECTOR: u16 = 0x510;
const DATA: u16 = 0x511;
const SIGNATURE: u16 = 0x0000;
const FILE_DIR: u16 = 0x0019;

fn select(key: u16) {
    unsafe { outw(SELECTOR, key) };
}

fn read(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = unsafe { inb(DATA) };
    }
}

pub fn present() -> bool {
    select(SIGNATURE);
    let mut sig = [0u8; 4];
    read(&mut sig);
    &sig == b"QEMU"
}

/// Reads the fw_cfg file called `name`, if the machine has one.
pub fn file(name: &str) -> Option<Vec<u8>> {
    if !present() {
        return None;
    }
    select(FILE_DIR);
    let mut count = [0u8; 4];
    read(&mut count);
    for _ in 0..u32::from_be_bytes(count).min(1024) {
        let mut entry = [0u8; 64];
        read(&mut entry);
        let size = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize;
        let key = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let end = entry[8..].iter().position(|&b| b == 0).unwrap_or(56);
        if &entry[8..8 + end] == name.as_bytes() {
            if size > 4 << 20 {
                return None;
            }
            select(key);
            let mut data = alloc::vec![0u8; size];
            read(&mut data);
            return Some(data);
        }
    }
    None
}

pub fn describe(blob: &Option<Vec<u8>>) -> String {
    match blob {
        Some(b) => alloc::format!("{} bytes", b.len()),
        None => String::from("absent"),
    }
}
