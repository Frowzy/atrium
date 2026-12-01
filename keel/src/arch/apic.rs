//! Local APIC (xAPIC MMIO or x2APIC MSRs), the APIC timer, and IPIs.

use crate::mem::paging::{Cache, map_mmio};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const TIMER_VECTOR: u8 = 0x20;
pub const RESCHEDULE_VECTOR: u8 = 0x21;
pub const SPURIOUS_VECTOR: u8 = 0xFF;

static X2APIC: AtomicBool = AtomicBool::new(false);
static XAPIC_BASE: AtomicU64 = AtomicU64::new(0);
/// APIC timer ticks per millisecond (divide-by-16), measured on the BSP.
static TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);

const REG_ID: u32 = 0x20;
const REG_TPR: u32 = 0x80;
const REG_EOI: u32 = 0xB0;
const REG_SVR: u32 = 0xF0;
const REG_ICR_LOW: u32 = 0x300;
const REG_ICR_HIGH: u32 = 0x310;
const REG_LVT_TIMER: u32 = 0x320;
const REG_TIMER_INIT: u32 = 0x380;
const REG_TIMER_CURRENT: u32 = 0x390;
const REG_TIMER_DIVIDE: u32 = 0x3E0;

fn read(reg: u32) -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        unsafe { x86::rdmsr(0x800 + (reg >> 4)) as u32 }
    } else {
        unsafe { ((XAPIC_BASE.load(Ordering::Relaxed) + reg as u64) as *const u32).read_volatile() }
    }
}

fn write(reg: u32, value: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        unsafe { x86::wrmsr(0x800 + (reg >> 4), value as u64) }
    } else {
        unsafe { ((XAPIC_BASE.load(Ordering::Relaxed) + reg as u64) as *mut u32).write_volatile(value) }
    }
}

/// Enables the local APIC on this CPU (call on every CPU).
pub fn enable(lapic_phys: u64) {
    let has_x2 = x86::cpuid(1, 0).ecx & (1 << 21) != 0;
    let mut base = unsafe { x86::rdmsr(x86::msr::IA32_APIC_BASE) };
    base |= 1 << 11; // global enable
    if has_x2 {
        base |= 1 << 10;
        X2APIC.store(true, Ordering::Relaxed);
    } else if XAPIC_BASE.load(Ordering::Relaxed) == 0 {
        XAPIC_BASE.store(map_mmio(lapic_phys, 4096, Cache::Uncached), Ordering::Relaxed);
    }
    unsafe { x86::wrmsr(x86::msr::IA32_APIC_BASE, base) };
    write(REG_TPR, 0);
    write(REG_SVR, 0x100 | SPURIOUS_VECTOR as u32);
}

pub fn is_x2apic() -> bool {
    X2APIC.load(Ordering::Relaxed)
}

pub fn id() -> u32 {
    if is_x2apic() { read(REG_ID) } else { read(REG_ID) >> 24 }
}

pub fn eoi() {
    write(REG_EOI, 0);
}

/// Measures the APIC timer rate against the TSC (BSP only).
pub fn calibrate_timer() -> u64 {
    write(REG_TIMER_DIVIDE, 0x3); // divide by 16
    write(REG_LVT_TIMER, 1 << 16); // masked, one-shot
    write(REG_TIMER_INIT, u32::MAX);
    let tsc_per_ms = crate::time::tsc_hz() / 1000;
    let start = x86::rdtsc();
    while x86::rdtsc() - start < tsc_per_ms * 10 {
        x86::pause();
    }
    let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
    write(REG_TIMER_INIT, 0);
    let per_ms = (elapsed as u64 / 10).max(1);
    TICKS_PER_MS.store(per_ms, Ordering::Relaxed);
    per_ms
}

/// Starts the periodic scheduler tick on this CPU.
pub fn start_timer(period_ms: u64) {
    write(REG_TIMER_DIVIDE, 0x3);
    write(REG_LVT_TIMER, (1 << 17) | TIMER_VECTOR as u32); // periodic
    let ticks = TICKS_PER_MS.load(Ordering::Relaxed) * period_ms;
    write(REG_TIMER_INIT, ticks.min(u32::MAX as u64) as u32);
}

fn send_icr(apic_id: u32, low: u32) {
    if is_x2apic() {
        unsafe { x86::wrmsr(0x830, (apic_id as u64) << 32 | low as u64) };
    } else {
        write(REG_ICR_HIGH, apic_id << 24);
        write(REG_ICR_LOW, low);
        for _ in 0..1_000_000 {
            if read(REG_ICR_LOW) & (1 << 12) == 0 {
                break;
            }
            x86::pause();
        }
    }
}

pub fn send_ipi(apic_id: u32, vector: u8) {
    send_icr(apic_id, vector as u32 | 1 << 14);
}

pub fn send_init(apic_id: u32) {
    send_icr(apic_id, 0x4500);
}

pub fn send_startup(apic_id: u32, page: u8) {
    send_icr(apic_id, 0x4600 | page as u32);
}

/// Masks the legacy 8259 PICs; Atrium uses only the APICs.
pub fn disable_legacy_pic() {
    unsafe {
        x86::outb(0x21, 0xFF);
        x86::outb(0xA1, 0xFF);
    }
}
