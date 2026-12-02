//! Threads and the scheduler: one global run queue, preemptive round robin
//! driven by the APIC timer, IPIs to wake idle CPUs.
//!
//! Switching follows the "finish on the other side" rule: the thread we leave
//! is only requeued by the *next* thread (in [`finish_switch`]), so no other
//! CPU can pick it up while we are still running on its stack.

use crate::arch::apic;
use crate::arch::idt::TrapFrame;
use crate::cpu::{PerCpu, this_cpu};
use crate::process::Process;
use crate::sync::SpinLock;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

pub const KERNEL_STACK_SIZE: usize = 64 * 1024;
pub const TICK_MS: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ready,
    Running,
    Blocked,
    Dead,
}

struct Inner {
    state: State,
    /// A wake arrived while the thread was not blocked: the next block()
    /// returns immediately.
    wake_pending: bool,
    /// A CPU is still executing on this thread's kernel stack.
    on_cpu: bool,
}

#[repr(C, align(16))]
struct FpuArea([u8; 512]);

pub struct Thread {
    pub id: u64,
    pub name: String,
    pub process: Option<Arc<Process>>,
    inner: SpinLock<Inner>,
    ksp: UnsafeCell<u64>,
    kstack: Option<Box<[u8]>>,
    fpu: UnsafeCell<FpuArea>,
    /// Absolute deadline in microseconds while sleeping, else 0.
    pub wake_at: AtomicU64,
    /// Result value delivered by whoever wakes the thread (e.g. a wait).
    pub wake_value: AtomicU64,
}

// SAFETY: `ksp` and `fpu` are only touched by the CPU switching the thread,
// with interrupts disabled; everything else is synchronised.
unsafe impl Sync for Thread {}
unsafe impl Send for Thread {}

impl Thread {
    pub fn state(&self) -> State {
        self.inner.lock().state
    }

    fn kstack_top(&self) -> u64 {
        match &self.kstack {
            Some(s) => (s.as_ptr() as u64 + s.len() as u64) & !0xF,
            None => 0,
        }
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        crate::kprintln!("thread {} ({}) reaped", self.id, self.name);
    }
}

static RUNQ: SpinLock<VecDeque<Arc<Thread>>> = SpinLock::new(VecDeque::new());
static SLEEPERS: SpinLock<Vec<Arc<Thread>>> = SpinLock::new(Vec::new());
static NEXT_TID: AtomicU64 = AtomicU64::new(1);
static FPU_TEMPLATE: SpinLock<[u8; 512]> = SpinLock::new([0; 512]);

global_asm!(
    r#"
.section .text
// keel_switch(save_rsp: *mut u64 [rdi], new_rsp: u64 [rsi])
.global keel_switch
keel_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

// First run of a kernel thread: r12 = entry, r13 = argument.
.global keel_kernel_thread_start
keel_kernel_thread_start:
    call keel_finish_switch
    sti
    mov rdi, r13
    call r12
    call keel_thread_exit
    ud2

// First run of a user thread: a TrapFrame sits right above us.
.global keel_user_thread_start
keel_user_thread_start:
    call keel_finish_switch
    jmp keel_trap_return
"#
);

unsafe extern "C" {
    fn keel_switch(save: *mut u64, new: u64);
    fn keel_kernel_thread_start();
    fn keel_user_thread_start();
}

fn new_thread(name: &str, process: Option<Arc<Process>>, with_stack: bool) -> Thread {
    let fpu = FpuArea(*FPU_TEMPLATE.lock());
    Thread {
        id: NEXT_TID.fetch_add(1, Ordering::Relaxed),
        name: String::from(name),
        process,
        inner: SpinLock::new(Inner { state: State::Ready, wake_pending: false, on_cpu: false }),
        ksp: UnsafeCell::new(0),
        kstack: with_stack.then(|| alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice()),
        fpu: UnsafeCell::new(fpu),
        wake_at: AtomicU64::new(0),
        wake_value: AtomicU64::new(0),
    }
}

/// Records the initial FPU state (after FNINIT) used for every new thread.
pub fn init_fpu_template() {
    let mut area = FpuArea([0; 512]);
    unsafe { core::arch::asm!("fninit", "fxsave64 [{}]", in(reg) area.0.as_mut_ptr(), options(nostack)) };
    // Default MXCSR: all exceptions masked.
    area.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes());
    *FPU_TEMPLATE.lock() = area.0;
}

/// Turns the code currently running on this CPU into its idle thread.
pub fn adopt_boot_context(cpu: &PerCpu, name: &str) {
    let t = Arc::new(new_thread(name, None, false));
    t.inner.lock().state = State::Running;
    t.inner.lock().on_cpu = true;
    unsafe {
        *cpu.current.get() = Some(t.clone());
        *cpu.idle.get() = Some(t);
    }
}

/// Pushes the initial switch frame onto a fresh kernel stack.
fn prepare_stack(t: &Thread, ret: u64, r12: u64, r13: u64, below: usize) {
    let top = t.kstack_top() - below as u64;
    let frame = [0u64, 0, r13, r12, 0, 0, ret]; // r15 r14 r13 r12 rbx rbp ret
    let sp = top - (frame.len() as u64) * 8;
    unsafe {
        core::ptr::copy_nonoverlapping(frame.as_ptr(), sp as *mut u64, frame.len());
        *t.ksp.get() = sp;
    }
}

pub fn spawn_kernel(name: &str, entry: extern "C" fn(u64), arg: u64) -> Arc<Thread> {
    let t = Arc::new(new_thread(name, None, true));
    prepare_stack(&t, keel_kernel_thread_start as *const () as u64, entry as *const () as u64, arg, 16);
    make_ready(t.clone());
    t
}

/// Creates a user thread that starts at `entry` with `rsp = stack` and
/// `rdi = arg`. It is not runnable until [`start`] is called.
pub fn create_user(process: Arc<Process>, name: &str, entry: u64, stack: u64, arg: u64) -> Arc<Thread> {
    let t = Arc::new(new_thread(name, Some(process), true));
    let frame = TrapFrame {
        rdi: arg,
        rip: entry,
        cs: crate::arch::gdt::USER_CS as u64,
        rflags: 0x202,
        rsp: stack,
        ss: crate::arch::gdt::USER_DS as u64,
        ..Default::default()
    };
    let size = core::mem::size_of::<TrapFrame>();
    let top = t.kstack_top();
    unsafe { core::ptr::write((top - size as u64) as *mut TrapFrame, frame) };
    prepare_stack(&t, keel_user_thread_start as *const () as u64, 0, 0, size);
    t
}

pub fn start(t: Arc<Thread>) {
    make_ready(t);
}

fn make_ready(t: Arc<Thread>) {
    t.inner.lock().state = State::Ready;
    RUNQ.lock().push_back(t);
    kick_idle_cpu();
}

/// Wakes an idle CPU (if any) so new work starts promptly.
fn kick_idle_cpu() {
    let me = this_cpu().index;
    for cpu in crate::cpu::all() {
        if cpu.index != me && cpu.online.load(Ordering::Relaxed) && cpu.is_idle.load(Ordering::Relaxed) {
            apic::send_ipi(cpu.apic_id, apic::RESCHEDULE_VECTOR);
            return;
        }
    }
}

pub fn current() -> Arc<Thread> {
    unsafe { (*this_cpu().current.get()).clone().expect("no current thread") }
}

/// Picks the next thread and switches to it. Interrupts must be disabled.
pub fn schedule() {
    let cpu = this_cpu();
    let current = unsafe { (*cpu.current.get()).clone().expect("no current thread") };
    let idle = unsafe { (*cpu.idle.get()).clone().expect("no idle thread") };
    let current_runnable = current.inner.lock().state == State::Running;
    let is_idle = Arc::ptr_eq(&current, &idle);

    let next = match RUNQ.lock().pop_front() {
        Some(t) => t,
        None if current_runnable => return,
        None => idle.clone(),
    };
    if Arc::ptr_eq(&next, &current) {
        next.inner.lock().state = State::Running;
        return;
    }
    let requeue = current_runnable && !is_idle;
    {
        let mut n = next.inner.lock();
        n.state = State::Running;
        n.on_cpu = true;
    }
    cpu.is_idle.store(Arc::ptr_eq(&next, &idle), Ordering::Relaxed);

    // Address space, kernel stack for ring transitions, FPU state.
    match &next.process {
        Some(p) => p.space.lock().activate(),
        // Never keep running on a process's tables it might free.
        None if current.process.is_some() => crate::mem::paging::activate_kernel_space(),
        None => {}
    }
    let top = next.kstack_top();
    if top != 0 {
        cpu.tables().set_kernel_stack(top);
        unsafe { (*(cpu as *const PerCpu as *mut PerCpu)).kernel_stack_top = top };
    }
    unsafe {
        core::arch::asm!("fxsave64 [{}]", in(reg) (*current.fpu.get()).0.as_mut_ptr(), options(nostack));
        core::arch::asm!("fxrstor64 [{}]", in(reg) (*next.fpu.get()).0.as_ptr(), options(nostack));
    }

    let save = current.ksp.get();
    let new_sp = unsafe { *next.ksp.get() };
    unsafe {
        *cpu.prev.get() = Some((current, requeue));
        *cpu.current.get() = Some(next);
    }
    drop(idle);
    unsafe { keel_switch(save, new_sp) };
    finish_switch();
}

/// Completes a switch on the new thread's side.
pub fn finish_switch() {
    let cpu = this_cpu();
    if let Some((prev, requeue)) = unsafe { (*cpu.prev.get()).take() } {
        let mut i = prev.inner.lock();
        i.on_cpu = false;
        let enqueue = (requeue && i.state == State::Running) || i.state == State::Ready;
        if enqueue {
            i.state = State::Ready;
        }
        drop(i);
        if enqueue {
            RUNQ.lock().push_back(prev);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn keel_finish_switch() {
    finish_switch();
}

/// Blocks the current thread until [`wake`] (returns at once if a wake is
/// already pending). Interrupts must be disabled.
pub fn block() {
    // Entering the scheduler with interrupts on lets a timer tick re-enter
    // it and lose this thread (a kernel thread did, silently, in M2.6).
    assert!(!x86::interrupts_enabled(), "block() called with interrupts enabled");
    let t = current();
    {
        let mut i = t.inner.lock();
        if i.wake_pending {
            i.wake_pending = false;
            return;
        }
        i.state = State::Blocked;
    }
    drop(t);
    schedule();
}

/// Makes a thread runnable (or records a pending wake).
pub fn wake(t: &Arc<Thread>) {
    let mut i = t.inner.lock();
    match i.state {
        State::Blocked => {
            i.state = State::Ready;
            if !i.on_cpu {
                drop(i);
                RUNQ.lock().push_back(t.clone());
                kick_idle_cpu();
            }
        }
        State::Running | State::Ready => i.wake_pending = true,
        State::Dead => {}
    }
}

/// Clears a stale pending wake (before re-arming a wait).
pub fn clear_pending_wake() {
    current().inner.lock().wake_pending = false;
}

/// Sleeps until the TSC-based clock reaches `deadline_us` (or a wake).
pub fn sleep_until(deadline_us: u64) {
    let t = current();
    t.wake_at.store(deadline_us, Ordering::Relaxed);
    {
        let mut sleepers = SLEEPERS.lock();
        if !sleepers.iter().any(|s| Arc::ptr_eq(s, &t)) {
            sleepers.push(t.clone());
        }
    }
    drop(t);
    block();
}

#[unsafe(no_mangle)]
pub extern "C" fn keel_thread_exit() -> ! {
    unsafe { x86::cli() };
    let t = current();
    t.inner.lock().state = State::Dead;
    if let Some(p) = &t.process {
        p.thread_exited(&t);
    }
    drop(t);
    schedule();
    unreachable!("dead thread rescheduled");
}

/// Timer interrupt: wake sleepers and preempt.
pub fn on_tick() {
    let cpu = this_cpu();
    cpu.ticks.fetch_add(1, Ordering::Relaxed);
    if cpu.index == 0 {
        let now = crate::time::now_us();
        let mut due = Vec::new();
        SLEEPERS.lock().retain(|t| {
            let at = t.wake_at.load(Ordering::Relaxed);
            if at != 0 && at <= now {
                due.push(t.clone());
                false
            } else {
                at != 0
            }
        });
        for t in due {
            t.wake_at.store(0, Ordering::Relaxed);
            wake(&t);
        }
    }
    schedule();
}

/// Removes a thread from the sleep list (its wait ended early).
pub fn cancel_sleep(t: &Arc<Thread>) {
    t.wake_at.store(0, Ordering::Relaxed);
}

/// The idle loop: sleep until an interrupt brings work.
pub fn idle_loop() -> ! {
    loop {
        unsafe { x86::sti() };
        x86::hlt();
        unsafe { x86::cli() };
        schedule();
    }
}

pub fn runnable_count() -> usize {
    RUNQ.lock().len()
}
