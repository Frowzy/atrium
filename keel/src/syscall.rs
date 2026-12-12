//! The system-call interface: SYSCALL entry, argument validation, dispatch.
//!
//! ABI: number in RAX; arguments in RDI, RSI, RDX, R10, R8, R9; result in RAX
//! (negative values are [`Error`] codes), a second result in RDX.

use crate::arch::gdt::{KERNEL_CS, KERNEL_DS};
use crate::arch::idt::TrapFrame;
use crate::object::{self, Error, Handle, Message, Object, channel_pair, rights};
use crate::process::{Process, USER_TOP};
use crate::sched;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::global_asm;

pub mod nr {
    pub const EXIT: u64 = 0;
    pub const LOG: u64 = 1;
    pub const YIELD: u64 = 2;
    pub const CLOCK_US: u64 = 3;
    pub const WALL_CLOCK: u64 = 4;
    pub const SLEEP_US: u64 = 5;
    pub const RANDOM: u64 = 6;
    pub const HANDLE_CLOSE: u64 = 10;
    pub const CHANNEL_CREATE: u64 = 20;
    pub const CHANNEL_SEND: u64 = 21;
    pub const CHANNEL_RECV: u64 = 22;
    pub const WAIT: u64 = 23;
    pub const MEM_CREATE: u64 = 30;
    pub const MEM_MAP: u64 = 31;
    pub const MEM_PHYS: u64 = 32;
    pub const IRQ_ACK: u64 = 40;
    pub const PCI_READ: u64 = 50;
    pub const PCI_WRITE: u64 = 51;
    pub const PCI_BAR: u64 = 52;
    pub const PCI_IRQ: u64 = 53;
    pub const PCI_INFO: u64 = 54;
    pub const IO_IN: u64 = 55;
    pub const IO_OUT: u64 = 56;
    pub const SPAWN: u64 = 60;
    pub const CODE_LOAD: u64 = 61;
}

global_asm!(
    r#"
.section .text
.global keel_syscall_entry
keel_syscall_entry:
    swapgs
    mov gs:[16], rsp
    mov rsp, gs:[8]
    push 0x1b
    push qword ptr gs:[16]
    push r11
    push 0x23
    push rcx
    push 0
    push 256
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    cld
    call keel_syscall
    jmp keel_trap_return
"#
);

unsafe extern "C" {
    fn keel_syscall_entry();
}

/// Programs SYSCALL on the current CPU.
pub fn init_cpu() {
    unsafe {
        x86::wrmsr(x86::msr::IA32_EFER, x86::rdmsr(x86::msr::IA32_EFER) | x86::msr::EFER_SCE);
        // SYSCALL: CS = KERNEL_CS, SS = KERNEL_DS. SYSRET base 0x10: SS = 0x1b, CS = 0x23.
        let star = (KERNEL_CS as u64) << 32 | ((KERNEL_DS as u64) << 48);
        x86::wrmsr(x86::msr::IA32_STAR, star);
        x86::wrmsr(x86::msr::IA32_LSTAR, keel_syscall_entry as *const () as u64);
        // Clear IF, DF, TF and AC on entry.
        x86::wrmsr(x86::msr::IA32_FMASK, 0x4_0700);
    }
}

fn process() -> Arc<Process> {
    sched::current().process.clone().expect("syscall from a kernel thread")
}

/// Validates that `[ptr, ptr + len)` is mapped user memory (writable if asked).
fn check_user(p: &Process, ptr: u64, len: u64, write: bool) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let end = ptr.checked_add(len).ok_or(Error::InvalidArgs)?;
    if end > USER_TOP {
        return Err(Error::InvalidArgs);
    }
    let space = p.space.lock();
    let mut page = ptr & !0xFFF;
    while page < end {
        let e = space.leaf_entry(page).ok_or(Error::InvalidArgs)?;
        let user = e & crate::mem::paging::USER != 0;
        let writable = e & crate::mem::paging::WRITABLE != 0;
        if !user || (write && !writable) {
            return Err(Error::InvalidArgs);
        }
        page += 4096;
    }
    Ok(())
}

fn read_user(p: &Process, ptr: u64, len: u64) -> Result<Vec<u8>, Error> {
    check_user(p, ptr, len, false)?;
    let mut v = alloc::vec![0u8; len as usize];
    if len > 0 {
        unsafe { core::ptr::copy_nonoverlapping(ptr as *const u8, v.as_mut_ptr(), len as usize) };
    }
    Ok(v)
}

fn write_user(p: &Process, ptr: u64, data: &[u8]) -> Result<(), Error> {
    check_user(p, ptr, data.len() as u64, true)?;
    if !data.is_empty() {
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
    }
    Ok(())
}

fn read_u64s(p: &Process, ptr: u64, count: u64) -> Result<Vec<u64>, Error> {
    let bytes = read_user(p, ptr, count.checked_mul(8).ok_or(Error::InvalidArgs)?)?;
    Ok(bytes.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect())
}

fn get(p: &Process, h: u64) -> Result<Handle, Error> {
    p.handles.lock().get(h).cloned()
}

#[unsafe(no_mangle)]
extern "sysv64" fn keel_syscall(f: &mut TrapFrame) {
    let (n, a0, a1, a2, a3, a4) = (f.rax, f.rdi, f.rsi, f.rdx, f.r10, f.r8);
    let mut second = 0u64;
    let result = dispatch(n, [a0, a1, a2, a3, a4], &mut second);
    f.rax = match result {
        Ok(v) => v,
        Err(e) => e as i64 as u64,
    };
    f.rdx = second;
}

fn dispatch(n: u64, a: [u64; 5], second: &mut u64) -> Result<u64, Error> {
    let p = process();
    match n {
        nr::EXIT => {
            crate::kprintln!("{} exited with code {}", p.name, a[0] as i64);
            drop(p);
            sched::keel_thread_exit();
        }
        nr::LOG => {
            let text = read_user(&p, a[0], a[1].min(4096))?;
            let s = core::str::from_utf8(&text).unwrap_or("<invalid utf-8>");
            crate::log::print(format_args!("[{}] {}\n", p.name, s.trim_end_matches('\n')));
            Ok(0)
        }
        nr::YIELD => {
            sched::schedule();
            Ok(0)
        }
        nr::CLOCK_US => Ok(crate::time::now_us()),
        nr::WALL_CLOCK => Ok(crate::time::unix_now()),
        nr::SLEEP_US => {
            drop(p);
            sched::sleep_until(crate::time::now_us() + a[0]);
            Ok(0)
        }
        nr::RANDOM => Ok(crate::random::next()),
        nr::HANDLE_CLOSE => {
            let h = p.handles.lock().remove(a[0])?;
            drop(h);
            Ok(0)
        }
        nr::CHANNEL_CREATE => {
            check_user(&p, a[0], 16, true)?;
            let (x, y) = channel_pair();
            let mut t = p.handles.lock();
            let hx = t.insert(Handle::new(Object::Channel(x), rights::ALL));
            let hy = t.insert(Handle::new(Object::Channel(y), rights::ALL));
            drop(t);
            let mut out = [0u8; 16];
            out[..8].copy_from_slice(&hx.to_le_bytes());
            out[8..].copy_from_slice(&hy.to_le_bytes());
            write_user(&p, a[0], &out)?;
            Ok(0)
        }
        nr::CHANNEL_SEND => channel_send(&p, a),
        nr::CHANNEL_RECV => channel_recv(&p, a, second),
        nr::WAIT => wait(p, a),
        nr::MEM_CREATE => {
            let mem = object::MemoryObject::allocate(a[0], a[1] & 1 != 0)?;
            let r = rights::ALL | if a[1] & 1 != 0 { rights::DMA } else { 0 };
            Ok(p.handles.lock().insert(Handle::new(Object::Memory(mem), r)))
        }
        nr::MEM_MAP => {
            let h = get(&p, a[0])?;
            let Object::Memory(mem) = &h.object else { return Err(Error::WrongType) };
            if h.rights & rights::MAP == 0 {
                return Err(Error::AccessDenied);
            }
            *second = mem.size;
            p.map(mem, h.rights & rights::WRITE != 0, false)
        }
        nr::MEM_PHYS => {
            let h = get(&p, a[0])?;
            let Object::Memory(mem) = &h.object else { return Err(Error::WrongType) };
            if h.rights & rights::DMA == 0 {
                return Err(Error::AccessDenied);
            }
            mem.pages.get(a[1] as usize).copied().ok_or(Error::InvalidArgs)
        }
        nr::IRQ_ACK => {
            let h = get(&p, a[0])?;
            let Object::Interrupt(irq) = &h.object else { return Err(Error::WrongType) };
            Ok(irq.ack())
        }
        nr::PCI_READ | nr::PCI_WRITE | nr::PCI_BAR | nr::PCI_IRQ | nr::PCI_INFO => pci_call(&p, n, a, second),
        // a = (handle, offset in the range, width 1/2/4, value for OUT)
        nr::IO_IN | nr::IO_OUT => {
            let h = get(&p, a[0])?;
            let Object::IoPorts { base, len } = h.object else { return Err(Error::WrongType) };
            let width = a[2];
            if !matches!(width, 1 | 2 | 4) || a[1] + width > len as u64 {
                return Err(Error::InvalidArgs);
            }
            let port = base + a[1] as u16;
            unsafe {
                if n == nr::IO_IN {
                    if h.rights & rights::READ == 0 {
                        return Err(Error::AccessDenied);
                    }
                    Ok(match width {
                        1 => x86::inb(port) as u64,
                        2 => x86::inw(port) as u64,
                        _ => x86::inl(port) as u64,
                    })
                } else {
                    if h.rights & rights::WRITE == 0 {
                        return Err(Error::AccessDenied);
                    }
                    match width {
                        1 => x86::outb(port, a[3] as u8),
                        2 => x86::outw(port, a[3] as u16),
                        _ => x86::outl(port, a[3] as u32),
                    }
                    Ok(0)
                }
            }
        }
        // a = (launcher, channel): a new process from the launcher's image,
        // holding only that channel (as "host"); returns its pid.
        nr::SPAWN => {
            let l = get(&p, a[0])?;
            let Object::Launcher { name, image } = l.object else { return Err(Error::WrongType) };
            let mut table = p.handles.lock();
            let ch = table.get(a[1])?;
            if !matches!(ch.object, Object::Channel(_)) {
                return Err(Error::WrongType);
            }
            if ch.rights & rights::TRANSFER == 0 {
                return Err(Error::AccessDenied);
            }
            let ch = table.remove(a[1])?;
            drop(table);
            let child = crate::loader::spawn(name, image, alloc::vec![("host", ch)], Vec::new(), true).map_err(|_| Error::NoMemory)?;
            Ok(child.pid)
        }
        // a = (ptr, len): the bytes become read+execute code; returns where.
        nr::CODE_LOAD => {
            if a[1] == 0 || a[1] > 16 << 20 {
                return Err(Error::InvalidArgs);
            }
            let code = read_user(&p, a[0], a[1])?;
            p.load_code(&code)
        }
        _ => Err(Error::NotSupported),
    }
}

fn channel_send(p: &Process, a: [u64; 5]) -> Result<u64, Error> {
    let h = get(p, a[0])?;
    let Object::Channel(ch) = &h.object else { return Err(Error::WrongType) };
    if h.rights & rights::WRITE == 0 {
        return Err(Error::AccessDenied);
    }
    if a[2] as usize > object::MAX_MESSAGE || a[4] as usize > object::MAX_HANDLES {
        return Err(Error::InvalidArgs);
    }
    let data = read_user(p, a[1], a[2])?;
    let ids = read_u64s(p, a[3], a[4])?;
    // Move the transferred handles out of the sender's table (all or nothing).
    let mut table = p.handles.lock();
    for &id in &ids {
        let t = table.get(id)?;
        if t.rights & rights::TRANSFER == 0 || id == a[0] {
            return Err(Error::AccessDenied);
        }
    }
    let handles: Vec<Handle> = ids.iter().map(|&id| table.remove(id)).collect::<Result<_, _>>()?;
    drop(table);
    match ch.send(Message { data, handles }) {
        Ok(()) => Ok(0),
        Err(e) => Err(e), // handles in a failed send are dropped (closed)
    }
}

fn channel_recv(p: &Process, a: [u64; 5], second: &mut u64) -> Result<u64, Error> {
    let h = get(p, a[0])?;
    let Object::Channel(ch) = &h.object else { return Err(Error::WrongType) };
    if h.rights & rights::READ == 0 {
        return Err(Error::AccessDenied);
    }
    check_user(p, a[1], a[2], true)?;
    check_user(p, a[3], a[4].checked_mul(8).ok_or(Error::InvalidArgs)?, true)?;
    match ch.recv(a[2] as usize, a[4] as usize) {
        Ok(msg) => {
            write_user(p, a[1], &msg.data)?;
            let mut ids = Vec::with_capacity(msg.handles.len() * 8);
            let mut table = p.handles.lock();
            for h in msg.handles {
                ids.extend_from_slice(&table.insert(h).to_le_bytes());
            }
            drop(table);
            write_user(p, a[3], &ids)?;
            *second = (ids.len() / 8) as u64;
            Ok(msg.data.len() as u64)
        }
        Err((e, need_data, need_handles)) => {
            *second = (need_data as u64) << 32 | need_handles as u64;
            Err(e)
        }
    }
}

/// wait(handles*, count, timeout_us): index of the first ready handle.
fn wait(p: Arc<Process>, a: [u64; 5]) -> Result<u64, Error> {
    if a[1] == 0 || a[1] > 64 {
        return Err(Error::InvalidArgs);
    }
    let ids = read_u64s(&p, a[0], a[1])?;
    let objects: Vec<Object> = ids.iter().map(|&id| get(&p, id).map(|h| h.object)).collect::<Result<_, _>>()?;
    drop(p);
    let deadline = if a[2] == u64::MAX { None } else { Some(crate::time::now_us().saturating_add(a[2])) };
    let me = sched::current();
    loop {
        sched::clear_pending_wake();
        for o in &objects {
            if let Some(q) = o.wait_queue() {
                q.add(&me);
            }
        }
        let ready = objects.iter().position(|o| o.ready().unwrap_or(false));
        let timed_out = deadline.is_some_and(|d| crate::time::now_us() >= d);
        if ready.is_some() || timed_out {
            for o in &objects {
                if let Some(q) = o.wait_queue() {
                    q.remove(&me);
                }
            }
            sched::cancel_sleep(&me);
            return match ready {
                Some(i) => Ok(i as u64),
                None => Err(Error::TimedOut),
            };
        }
        match deadline {
            Some(d) => sched::sleep_until(d),
            None => sched::block(),
        }
    }
}

fn pci_call(p: &Process, n: u64, a: [u64; 5], second: &mut u64) -> Result<u64, Error> {
    let h = get(p, a[0])?;
    let Object::Device(dev) = &h.object else { return Err(Error::WrongType) };
    match n {
        nr::PCI_INFO => {
            *second = (dev.class as u64) << 8 | dev.subclass as u64;
            Ok((dev.vendor as u64) << 16 | dev.device as u64)
        }
        nr::PCI_READ => {
            let off = a[1] as u16;
            if off >= 4096 {
                return Err(Error::InvalidArgs);
            }
            Ok(match a[2] {
                1 => dev.read8(off) as u64,
                2 => dev.read16(off) as u64,
                _ => dev.read32(off) as u64,
            })
        }
        nr::PCI_WRITE => {
            // Drivers may touch capability structures, not BARs or IDs.
            let off = a[1] as u16;
            if !(0x40..4096).contains(&off) {
                return Err(Error::AccessDenied);
            }
            match a[2] {
                2 => dev.write16(off, a[3] as u16),
                4 => dev.write32(off, a[3] as u32),
                _ => return Err(Error::InvalidArgs),
            }
            Ok(0)
        }
        nr::PCI_BAR => {
            let bar = *dev.bars.get(a[1] as usize).ok_or(Error::InvalidArgs)?;
            if bar.io || bar.size == 0 {
                return Err(Error::NotFound);
            }
            let mem = object::MemoryObject::device(bar.phys, bar.size, crate::mem::paging::Cache::Uncached);
            *second = bar.size;
            Ok(p.handles.lock().insert(Handle::new(Object::Memory(mem), rights::READ | rights::WRITE | rights::MAP)))
        }
        nr::PCI_IRQ => {
            let irq = object::allocate_interrupt()?;
            dev.route_msix(a[1] as u16, &irq, crate::cpu::all()[0].apic_id)?;
            Ok(p.handles.lock().insert(Handle::new(Object::Interrupt(irq), rights::READ)))
        }
        _ => Err(Error::NotSupported),
    }
}
