//! Per-CPU state, reached through the GS base in kernel mode.

use crate::arch::gdt::CpuTables;
use crate::sched::Thread;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Field offsets used by assembly: keep `self_ptr`, `kernel_stack_top` and
/// `user_rsp` first.
#[repr(C)]
pub struct PerCpu {
    pub self_ptr: u64,
    pub kernel_stack_top: u64,
    pub user_rsp: u64,
    pub index: usize,
    pub apic_id: u32,
    pub tables: *mut CpuTables,
    pub current: UnsafeCell<Option<Arc<Thread>>>,
    pub idle: UnsafeCell<Option<Arc<Thread>>>,
    /// The thread just switched away from, finished by the next thread.
    pub prev: UnsafeCell<Option<(Arc<Thread>, bool)>>,
    pub ticks: AtomicU64,
    pub is_idle: AtomicBool,
    pub online: AtomicBool,
}

// SAFETY: the UnsafeCell fields are only touched by the owning CPU with
// interrupts disabled.
unsafe impl Sync for PerCpu {}
unsafe impl Send for PerCpu {}

pub const GS_KERNEL_STACK: usize = 8;
pub const GS_USER_RSP: usize = 16;

static CPUS: crate::sync::SpinLock<Vec<&'static PerCpu>> = crate::sync::SpinLock::new(Vec::new());
static ONLINE: AtomicUsize = AtomicUsize::new(0);

/// Creates and installs this CPU's per-CPU block (GS base).
pub fn install(index: usize, apic_id: u32, tables: &'static mut CpuTables) -> &'static PerCpu {
    let cpu = Box::leak(Box::new(PerCpu {
        self_ptr: 0,
        kernel_stack_top: 0,
        user_rsp: 0,
        index,
        apic_id,
        tables,
        current: UnsafeCell::new(None),
        idle: UnsafeCell::new(None),
        prev: UnsafeCell::new(None),
        ticks: AtomicU64::new(0),
        is_idle: AtomicBool::new(false),
        online: AtomicBool::new(true),
    }));
    cpu.self_ptr = cpu as *mut PerCpu as u64;
    unsafe {
        x86::wrmsr(x86::msr::IA32_GS_BASE, cpu.self_ptr);
        x86::wrmsr(x86::msr::IA32_KERNEL_GS_BASE, 0);
    }
    CPUS.lock().push(cpu);
    ONLINE.fetch_add(1, Ordering::SeqCst);
    cpu
}

#[inline]
pub fn this_cpu() -> &'static PerCpu {
    let p: u64;
    unsafe { core::arch::asm!("mov {}, gs:[0]", out(reg) p, options(nostack, preserves_flags, readonly)) };
    unsafe { &*(p as *const PerCpu) }
}

pub fn online_count() -> usize {
    ONLINE.load(Ordering::SeqCst)
}

pub fn all() -> Vec<&'static PerCpu> {
    CPUS.lock().clone()
}

impl PerCpu {
    pub fn tables(&self) -> &'static mut CpuTables {
        unsafe { &mut *self.tables }
    }
}

/// Turns on x87/SSE for user threads (the kernel itself never uses them).
pub fn enable_sse() {
    unsafe {
        let cr0 = x86::read_cr0();
        x86::write_cr0((cr0 & !(1 << 2)) | (1 << 1)); // EM off, MP on
        x86::write_cr4(x86::read_cr4() | x86::cr4::OSFXSR | x86::cr4::OSXMMEXCPT);
    }
}

/// Turns on the protection features this CPU supports.
pub fn enable_protections() {
    let leaf7 = x86::cpuid(7, 0);
    let mut cr4 = x86::read_cr4();
    if leaf7.ebx & (1 << 7) != 0 {
        cr4 |= x86::cr4::SMEP;
    }
    if leaf7.ecx & (1 << 2) != 0 {
        cr4 |= x86::cr4::UMIP;
    }
    unsafe { x86::write_cr4(cr4) };
}
