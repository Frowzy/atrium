//! Time: TSC calibration against the legacy PIT, and the CMOS real-time clock.

use core::sync::atomic::{AtomicU64, Ordering};
use x86::{inb, outb};

static TSC_HZ: AtomicU64 = AtomicU64::new(0);
/// Unix time (seconds) at the TSC value stored in `EPOCH_TSC`.
static EPOCH_UNIX: AtomicU64 = AtomicU64::new(0);
static EPOCH_TSC: AtomicU64 = AtomicU64::new(0);

const PIT_HZ: u64 = 1_193_182;

/// Measures the TSC frequency over ~10 ms of PIT channel 2.
pub fn calibrate_tsc() -> u64 {
    const TICKS: u16 = 11_932; // ~10 ms
    let hz = unsafe {
        // Gate on, speaker off; channel 2, lobyte/hibyte, mode 0, binary.
        let port61 = inb(0x61);
        outb(0x61, (port61 & !0x02) | 0x01);
        outb(0x43, 0xB0);
        outb(0x42, (TICKS & 0xFF) as u8);
        outb(0x42, (TICKS >> 8) as u8);
        // Restart the count by toggling the gate.
        let v = inb(0x61) & !0x01;
        outb(0x61, v);
        outb(0x61, v | 0x01);
        let start = x86::rdtsc();
        let mut spins = 0u64;
        while inb(0x61) & 0x20 == 0 {
            spins += 1;
            if spins > 50_000_000 {
                break;
            }
        }
        let end = x86::rdtsc();
        outb(0x61, port61);
        if spins > 50_000_000 { 0 } else { (end - start) * PIT_HZ / TICKS as u64 }
    };
    let hz = if hz < 10_000_000 { 2_000_000_000 } else { hz };
    TSC_HZ.store(hz, Ordering::Relaxed);
    hz
}

pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed).max(1)
}

pub fn tsc_to_us(ticks: u64) -> u64 {
    ((ticks as u128) * 1_000_000 / tsc_hz() as u128) as u64
}

/// Microseconds since an arbitrary point (TSC based).
pub fn now_us() -> u64 {
    tsc_to_us(x86::rdtsc())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DateTime {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

fn cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg | 0x80); // keep NMIs masked while selecting
        inb(0x71)
    }
}

fn read_raw(century_reg: u8) -> [u8; 7] {
    for _ in 0..1_000_000 {
        if cmos(0x0A) & 0x80 == 0 {
            break;
        }
        x86::pause();
    }
    let century = if century_reg != 0 { cmos(century_reg) } else { 0 };
    [cmos(0x00), cmos(0x02), cmos(0x04), cmos(0x07), cmos(0x08), cmos(0x09), century]
}

/// Reads the CMOS clock (assumed to hold UTC, as QEMU and Atrium set it).
pub fn read_rtc(century_reg: u8) -> DateTime {
    let mut raw = read_raw(century_reg);
    for _ in 0..5 {
        let again = read_raw(century_reg);
        if again == raw {
            break;
        }
        raw = again;
    }
    let status_b = cmos(0x0B);
    let bcd = status_b & 0x04 == 0;
    let decode = |v: u8| if bcd { ((v >> 4) * 10 + (v & 0x0F)) as u32 } else { v as u32 };
    let pm = raw[2] & 0x80 != 0;
    let mut hour = decode(raw[2] & 0x7F);
    if status_b & 0x02 == 0 {
        // 12-hour clock.
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let century = if raw[6] != 0 { decode(raw[6]) } else { 20 };
    DateTime {
        year: century * 100 + decode(raw[5]),
        month: decode(raw[4]),
        day: decode(raw[3]),
        hour,
        minute: decode(raw[1]),
        second: decode(raw[0]),
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl DateTime {
    pub fn unix(&self) -> u64 {
        let days = days_from_civil(self.year as i64, self.month, self.day);
        (days * 86_400 + (self.hour * 3600 + self.minute * 60 + self.second) as i64).max(0) as u64
    }

    pub fn from_unix(t: u64) -> DateTime {
        let days = (t / 86_400) as i64;
        let secs = t % 86_400;
        // Inverse of days_from_civil.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + if month <= 2 { 1 } else { 0 }) as u32;
        DateTime {
            year,
            month,
            day,
            hour: (secs / 3600) as u32,
            minute: (secs % 3600 / 60) as u32,
            second: (secs % 60) as u32,
        }
    }
}

/// Anchors wall-clock time to the TSC.
pub fn init_wall_clock(century_reg: u8) -> DateTime {
    let dt = read_rtc(century_reg);
    EPOCH_TSC.store(x86::rdtsc(), Ordering::Relaxed);
    EPOCH_UNIX.store(dt.unix(), Ordering::Relaxed);
    dt
}

/// Current Unix time in seconds.
pub fn unix_now() -> u64 {
    let elapsed = x86::rdtsc().saturating_sub(EPOCH_TSC.load(Ordering::Relaxed)) / tsc_hz();
    EPOCH_UNIX.load(Ordering::Relaxed) + elapsed
}
