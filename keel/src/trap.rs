//! Trap dispatch: exceptions, interrupts, and the kernel panic path.

use crate::arch::idt::{EXCEPTION_NAMES, TrapFrame};
use crate::log::print_unlocked;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::apic;

pub fn dispatch(frame: &mut TrapFrame) {
    match frame.vector {
        3 => {
            crate::kprintln!("breakpoint at {:#x}", frame.rip);
        }
        0..=31 if frame.from_user() => user_exception(frame),
        0..=31 => fatal_exception(frame),
        v if crate::object::is_device_vector(v) => {
            apic::eoi();
            crate::object::fire(v as u8);
        }
        v if v == apic::TIMER_VECTOR as u64 => {
            apic::eoi();
            crate::sched::on_tick();
        }
        v if v == apic::RESCHEDULE_VECTOR as u64 => {
            apic::eoi();
            crate::sched::schedule();
        }
        v if v == apic::SPURIOUS_VECTOR as u64 => {}
        v => {
            apic::eoi();
            crate::kprintln!("unexpected interrupt vector {v}");
        }
    }
}

/// A user process faulted: report it and end the thread.
fn user_exception(frame: &TrapFrame) -> ! {
    let name = EXCEPTION_NAMES[frame.vector as usize];
    let t = crate::sched::current();
    let pname = t.process.as_ref().map(|p| p.name.clone()).unwrap_or_default();
    crate::kprintln!(
        "{pname}: {name} at rip {:#x} (error {:#x}, cr2 {:#x}); stopping it",
        frame.rip,
        frame.error,
        x86::read_cr2()
    );
    drop(t);
    crate::sched::keel_thread_exit()
}

fn fatal_exception(frame: &TrapFrame) -> ! {
    let name = EXCEPTION_NAMES[frame.vector as usize];
    let cr2 = x86::read_cr2();
    begin_panic();
    print_unlocked(format_args!(
        "\n[keel] FATAL: {name} (vector {}, error {:#x}) at rip {:#x}\n",
        frame.vector, frame.error, frame.rip
    ));
    if frame.vector == 14 {
        let e = frame.error;
        print_unlocked(format_args!(
            "[keel]   page fault address {cr2:#x}: {} {} {}{}\n",
            if e & 1 != 0 { "protection" } else { "not-present" },
            if e & 2 != 0 { "write" } else { "read" },
            if e & 4 != 0 { "user" } else { "kernel" },
            if e & 16 != 0 { " instruction-fetch" } else { "" },
        ));
    }
    dump_frame(frame);
    backtrace(frame.rbp);
    end_panic()
}

pub fn dump_frame(f: &TrapFrame) {
    print_unlocked(format_args!(
        "[keel]   rax {:016x} rbx {:016x} rcx {:016x} rdx {:016x}\n\
         [keel]   rsi {:016x} rdi {:016x} rbp {:016x} rsp {:016x}\n\
         [keel]   r8  {:016x} r9  {:016x} r10 {:016x} r11 {:016x}\n\
         [keel]   r12 {:016x} r13 {:016x} r14 {:016x} r15 {:016x}\n\
         [keel]   cs {:x} ss {:x} rflags {:x}\n",
        f.rax, f.rbx, f.rcx, f.rdx, f.rsi, f.rdi, f.rbp, f.rsp, f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14,
        f.r15, f.cs, f.ss, f.rflags
    ));
}

/// Walks the frame-pointer chain (kernel is built with frame pointers).
pub fn backtrace(mut rbp: u64) {
    print_unlocked(format_args!("[keel]   backtrace:\n"));
    for _ in 0..24 {
        if rbp < bootinfo::DIRECT_MAP_BASE || rbp % 8 != 0 {
            break;
        }
        let ret = unsafe { *((rbp + 8) as *const u64) };
        if ret == 0 {
            break;
        }
        print_unlocked(format_args!("[keel]     {ret:#x}\n"));
        rbp = unsafe { *(rbp as *const u64) };
    }
}

static PANICKING: AtomicBool = AtomicBool::new(false);

fn begin_panic() {
    unsafe { x86::cli() };
    if PANICKING.swap(true, Ordering::SeqCst) {
        // Nested panic: just stop.
        x86::halt_forever();
    }
}

fn end_panic() -> ! {
    crate::display::panic_band();
    print_unlocked(format_args!("[keel] system halted\n"));
    x86::halt_forever()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    begin_panic();
    print_unlocked(format_args!("\n[keel] PANIC: {info}\n"));
    let rbp: u64;
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp) };
    backtrace(rbp);
    end_panic()
}
