//! 16550-compatible UART on COM1, used for the boot and kernel log.

use crate::{inb, outb};
use core::fmt;

pub const COM1: u16 = 0x3F8;

/// Programs COM1 for 115200 baud, 8N1, FIFOs on.
///
/// # Safety
/// Takes ownership of the COM1 I/O ports.
pub unsafe fn init() {
    unsafe {
        outb(COM1 + 1, 0x00); // interrupts off
        outb(COM1 + 3, 0x80); // DLAB on
        outb(COM1, 0x01); // divisor 1 = 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1, DLAB off
        outb(COM1 + 2, 0xC7); // FIFO on, cleared, 14-byte threshold
        outb(COM1 + 4, 0x0B); // DTR, RTS, OUT2
    }
}

pub fn write_byte(byte: u8) {
    // Bounded wait: on machines without a UART the status port reads 0xFF.
    for _ in 0..100_000 {
        if unsafe { inb(COM1 + 5) } & 0x20 != 0 {
            break;
        }
        crate::pause();
    }
    unsafe { outb(COM1, byte) }
}

pub fn write_bytes(bytes: &[u8]) {
    for &b in bytes {
        if b == b'\n' {
            write_byte(b'\r');
        }
        write_byte(b);
    }
}

/// Non-blocking read of one received byte.
pub fn try_read_byte() -> Option<u8> {
    if unsafe { inb(COM1 + 5) } & 0x01 != 0 { Some(unsafe { inb(COM1) }) } else { None }
}

/// `core::fmt::Write` adapter. Not synchronised: callers serialise access.
pub struct SerialWriter;

impl fmt::Write for SerialWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_bytes(s.as_bytes());
        Ok(())
    }
}
