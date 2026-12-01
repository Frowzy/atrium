//! Minimal x86-64 primitives shared by Ignition, Keel and drivers.
//! Written from the Intel SDM; every function is a thin wrapper over one or
//! two instructions.
#![no_std]

use core::arch::asm;

pub mod serial;

// ---------------------------------------------------------------- port I/O

/// # Safety
/// Port I/O can reconfigure hardware; the caller must own the port.
#[inline]
pub unsafe fn outb(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags)) }
}

/// # Safety
/// See [`outb`].
#[inline]
pub unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe { asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags)) }
    value
}

/// # Safety
/// See [`outb`].
#[inline]
pub unsafe fn outw(port: u16, value: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags)) }
}

/// # Safety
/// See [`outb`].
#[inline]
pub unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    unsafe { asm!("in ax, dx", out("ax") value, in("dx") port, options(nomem, nostack, preserves_flags)) }
    value
}

/// # Safety
/// See [`outb`].
#[inline]
pub unsafe fn outl(port: u16, value: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags)) }
}

/// # Safety
/// See [`outb`].
#[inline]
pub unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe { asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack, preserves_flags)) }
    value
}

// ------------------------------------------------------------------- CPUID

#[derive(Clone, Copy, Debug, Default)]
pub struct Cpuid {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// Executes CPUID. RBX is reserved by LLVM, so it is saved around the call.
#[inline]
pub fn cpuid(leaf: u32, subleaf: u32) -> Cpuid {
    let (eax, ebx, ecx, edx): (u32, u64, u32, u32);
    unsafe {
        asm!(
            "mov {saved}, rbx",
            "cpuid",
            "xchg {saved}, rbx",
            saved = out(reg) ebx,
            inout("eax") leaf => eax,
            inout("ecx") subleaf => ecx,
            out("edx") edx,
            options(nomem, nostack, preserves_flags),
        )
    }
    Cpuid { eax, ebx: ebx as u32, ecx, edx }
}

pub fn max_extended_leaf() -> u32 {
    cpuid(0x8000_0000, 0).eax
}

/// Physical address width in bits (CPUID 0x8000_0008), default 36.
pub fn physical_address_bits() -> u32 {
    if max_extended_leaf() >= 0x8000_0008 { cpuid(0x8000_0008, 0).eax & 0xff } else { 36 }
}

pub fn has_1gib_pages() -> bool {
    max_extended_leaf() >= 0x8000_0001 && cpuid(0x8000_0001, 0).edx & (1 << 26) != 0
}

pub fn has_nx() -> bool {
    max_extended_leaf() >= 0x8000_0001 && cpuid(0x8000_0001, 0).edx & (1 << 20) != 0
}

// -------------------------------------------------------------------- MSRs

pub mod msr {
    pub const IA32_APIC_BASE: u32 = 0x1B;
    pub const IA32_PAT: u32 = 0x277;
    pub const IA32_EFER: u32 = 0xC000_0080;
    pub const IA32_STAR: u32 = 0xC000_0081;
    pub const IA32_LSTAR: u32 = 0xC000_0082;
    pub const IA32_FMASK: u32 = 0xC000_0084;
    pub const IA32_FS_BASE: u32 = 0xC000_0100;
    pub const IA32_GS_BASE: u32 = 0xC000_0101;
    pub const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
    pub const IA32_TSC_DEADLINE: u32 = 0x6E0;

    pub const EFER_SCE: u64 = 1 << 0;
    pub const EFER_NXE: u64 = 1 << 11;
}

/// # Safety
/// Reading a non-existent MSR faults.
#[inline]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) }
    (hi as u64) << 32 | lo as u64
}

/// # Safety
/// MSRs control fundamental CPU behaviour.
#[inline]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32,
             options(nostack, preserves_flags))
    }
}

// --------------------------------------------------------- control registers

pub mod cr0 {
    pub const WP: u64 = 1 << 16;
}

pub mod cr4 {
    pub const PGE: u64 = 1 << 7;
    pub const OSFXSR: u64 = 1 << 9;
    pub const OSXMMEXCPT: u64 = 1 << 10;
    pub const UMIP: u64 = 1 << 11;
    pub const LA57: u64 = 1 << 12;
    pub const FSGSBASE: u64 = 1 << 16;
    pub const PCIDE: u64 = 1 << 17;
    pub const OSXSAVE: u64 = 1 << 18;
    pub const SMEP: u64 = 1 << 20;
    pub const SMAP: u64 = 1 << 21;
}

macro_rules! control_register {
    ($read:ident, $write:ident, $reg:literal) => {
        #[inline]
        pub fn $read() -> u64 {
            let value: u64;
            unsafe { asm!(concat!("mov {}, ", $reg), out(reg) value, options(nomem, nostack, preserves_flags)) }
            value
        }
        /// # Safety
        /// Control registers change paging, protection and caching.
        #[inline]
        pub unsafe fn $write(value: u64) {
            unsafe { asm!(concat!("mov ", $reg, ", {}"), in(reg) value, options(nostack, preserves_flags)) }
        }
    };
}

control_register!(read_cr0, write_cr0, "cr0");
control_register!(read_cr3, write_cr3, "cr3");
control_register!(read_cr4, write_cr4, "cr4");

#[inline]
pub fn read_cr2() -> u64 {
    let value: u64;
    unsafe { asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

// -------------------------------------------------------------------- misc

#[inline]
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) }
    (hi as u64) << 32 | lo as u64
}

#[inline]
pub fn rflags() -> u64 {
    let value: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) value, options(nomem, preserves_flags)) }
    value
}

pub const RFLAGS_IF: u64 = 1 << 9;

#[inline]
pub fn interrupts_enabled() -> bool {
    rflags() & RFLAGS_IF != 0
}

/// # Safety
/// The caller must be prepared for interrupts to be masked.
#[inline]
pub unsafe fn cli() {
    unsafe { asm!("cli", options(nomem, nostack)) }
}

/// # Safety
/// An IDT able to handle every unmasked interrupt must be loaded.
#[inline]
pub unsafe fn sti() {
    unsafe { asm!("sti", options(nomem, nostack)) }
}

#[inline]
pub fn hlt() {
    unsafe { asm!("hlt", options(nomem, nostack, preserves_flags)) }
}

#[inline]
pub fn pause() {
    unsafe { asm!("pause", options(nomem, nostack, preserves_flags)) }
}

/// # Safety
/// Only invalidates a TLB entry; harmless but privileged.
#[inline]
pub unsafe fn invlpg(addr: u64) {
    unsafe { asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags)) }
}

/// Stops this CPU forever (interrupts masked).
pub fn halt_forever() -> ! {
    loop {
        unsafe { cli() };
        hlt();
    }
}

/// Reads a random 64-bit value from the hardware conditioner (RDSEED), with
/// RDRAND as a fallback. Returns `None` if neither instruction is available or
/// both keep failing.
pub fn hardware_random() -> Option<u64> {
    let leaf7 = cpuid(7, 0);
    let leaf1 = cpuid(1, 0);
    let has_rdseed = leaf7.ebx & (1 << 18) != 0;
    let has_rdrand = leaf1.ecx & (1 << 30) != 0;
    for _ in 0..128 {
        if has_rdseed {
            let (value, ok): (u64, u8);
            unsafe { asm!("rdseed {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) }
            if ok != 0 {
                return Some(value);
            }
        }
        if has_rdrand {
            let (value, ok): (u64, u8);
            unsafe { asm!("rdrand {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) }
            if ok != 0 {
                return Some(value);
            }
        }
        if !has_rdseed && !has_rdrand {
            return None;
        }
        pause();
    }
    None
}
