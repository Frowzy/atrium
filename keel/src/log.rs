//! The kernel log: COM1 serial, one lock, line-oriented.

use crate::sync::SpinLock;
use core::fmt::{self, Write};

static LOG: SpinLock<()> = SpinLock::new(());

pub fn print(args: fmt::Arguments) {
    let _guard = LOG.lock();
    let _ = x86::serial::SerialWriter.write_fmt(args);
}

/// Prints even if the log lock is held (panic path).
pub fn print_unlocked(args: fmt::Arguments) {
    if let Some(_guard) = LOG.try_lock() {
        let _ = x86::serial::SerialWriter.write_fmt(args);
    } else {
        unsafe { LOG.force_unlock() };
        let _ = x86::serial::SerialWriter.write_fmt(args);
    }
}

#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {
        $crate::log::print(format_args!("[keel] {}\n", format_args!($($arg)*)))
    };
}
