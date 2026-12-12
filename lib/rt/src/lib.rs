//! The Atrium user-space runtime: entry point, heap, syscalls, handles,
//! channels, logging and the bootstrap capabilities every server starts with.
#![no_std]

extern crate alloc;

pub use proto;

pub mod vault;

use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

// ------------------------------------------------------------------ syscalls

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

/// Raw system call; returns (rax, rdx).
#[inline]
pub fn syscall(n: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> (u64, u64) {
    let (rax, rdx): (u64, u64);
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") n => rax,
            in("rdi") a0,
            in("rsi") a1,
            inlateout("rdx") a2 => rdx,
            in("r10") a3,
            in("r8") a4,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    (rax, rdx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    BadHandle,
    WrongType,
    AccessDenied,
    ShouldWait,
    PeerClosed,
    BufferTooSmall,
    InvalidArgs,
    NoMemory,
    TimedOut,
    NotFound,
    NotSupported,
    Other(i64),
}

impl Error {
    fn from_code(c: i64) -> Error {
        match c {
            -1 => Error::BadHandle,
            -2 => Error::WrongType,
            -3 => Error::AccessDenied,
            -4 => Error::ShouldWait,
            -5 => Error::PeerClosed,
            -6 => Error::BufferTooSmall,
            -7 => Error::InvalidArgs,
            -8 => Error::NoMemory,
            -9 => Error::TimedOut,
            -10 => Error::NotFound,
            -11 => Error::NotSupported,
            other => Error::Other(other),
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;

fn check((rax, rdx): (u64, u64)) -> Result<(u64, u64)> {
    let v = rax as i64;
    if (-64..0).contains(&v) { Err(Error::from_code(v)) } else { Ok((rax, rdx)) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Handle(pub u64);

impl Handle {
    pub const INVALID: Handle = Handle(0);
    pub fn close(self) {
        let _ = syscall(nr::HANDLE_CLOSE, self.0, 0, 0, 0, 0);
    }
}

pub fn exit(code: i64) -> ! {
    syscall(nr::EXIT, code as u64, 0, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

pub fn log(s: &str) {
    syscall(nr::LOG, s.as_ptr() as u64, s.len() as u64, 0, 0, 0);
}

pub fn yield_now() {
    syscall(nr::YIELD, 0, 0, 0, 0, 0);
}

/// Monotonic microseconds.
pub fn now_us() -> u64 {
    syscall(nr::CLOCK_US, 0, 0, 0, 0, 0).0
}

/// Unix time in seconds.
pub fn unix_time() -> u64 {
    syscall(nr::WALL_CLOCK, 0, 0, 0, 0, 0).0
}

pub fn sleep_us(us: u64) {
    syscall(nr::SLEEP_US, us, 0, 0, 0, 0);
}

/// Seed-quality randomness from the kernel (hardware entropy).
pub fn random_u64() -> u64 {
    syscall(nr::RANDOM, 0, 0, 0, 0, 0).0
}

pub fn fill_random(buf: &mut [u8]) {
    for chunk in buf.chunks_mut(8) {
        let r = random_u64().to_le_bytes();
        chunk.copy_from_slice(&r[..chunk.len()]);
    }
}

// ------------------------------------------------------------------ channels

pub fn channel() -> Result<(Handle, Handle)> {
    let mut out = [0u64; 2];
    check(syscall(nr::CHANNEL_CREATE, out.as_mut_ptr() as u64, 0, 0, 0, 0))?;
    Ok((Handle(out[0]), Handle(out[1])))
}

pub fn send(ch: Handle, data: &[u8], handles: &[Handle]) -> Result<()> {
    let ids: Vec<u64> = handles.iter().map(|h| h.0).collect();
    check(syscall(nr::CHANNEL_SEND, ch.0, data.as_ptr() as u64, data.len() as u64, ids.as_ptr() as u64, ids.len() as u64))?;
    Ok(())
}

/// Receives one message without blocking (`ShouldWait` if none).
pub fn try_recv(ch: Handle) -> Result<(Vec<u8>, Vec<Handle>)> {
    let mut data = alloc::vec![0u8; 4096];
    let mut ids = [0u64; 16];
    loop {
        match check(syscall(
            nr::CHANNEL_RECV,
            ch.0,
            data.as_mut_ptr() as u64,
            data.len() as u64,
            ids.as_mut_ptr() as u64,
            ids.len() as u64,
        )) {
            Ok((len, n)) => {
                data.truncate(len as usize);
                return Ok((data, ids[..n as usize].iter().map(|&i| Handle(i)).collect()));
            }
            Err(Error::BufferTooSmall) => {
                // rdx carried the sizes needed; just grow and retry.
                let need = data.len() * 4;
                data.resize(need, 0);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Blocks until a message arrives, then returns it.
pub fn recv(ch: Handle) -> Result<(Vec<u8>, Vec<Handle>)> {
    loop {
        match try_recv(ch) {
            Err(Error::ShouldWait) => {
                wait(&[ch], None)?;
            }
            other => return other,
        }
    }
}

/// Waits until one of `handles` is ready; returns its index.
pub fn wait(handles: &[Handle], timeout_us: Option<u64>) -> Result<usize> {
    let ids: Vec<u64> = handles.iter().map(|h| h.0).collect();
    let t = timeout_us.unwrap_or(u64::MAX);
    check(syscall(nr::WAIT, ids.as_ptr() as u64, ids.len() as u64, t, 0, 0)).map(|(i, _)| i as usize)
}

// -------------------------------------------------------------------- processes

/// Starts a process from a launcher's image, handing it `ch` (as "host").
pub fn spawn(launcher: Handle, ch: Handle) -> Result<u64> {
    check(syscall(nr::SPAWN, launcher.0, ch.0, 0, 0, 0)).map(|(pid, _)| pid)
}

/// Makes `code` executable: Keel copies it into fresh read+execute pages.
pub fn code_load(code: &[u8]) -> Result<*const u8> {
    check(syscall(nr::CODE_LOAD, code.as_ptr() as u64, code.len() as u64, 0, 0, 0)).map(|(a, _)| a as *const u8)
}

// -------------------------------------------------------------------- memory

pub fn mem_create(size: u64, contiguous: bool) -> Result<Handle> {
    check(syscall(nr::MEM_CREATE, size, contiguous as u64, 0, 0, 0)).map(|(h, _)| Handle(h))
}

/// Maps a memory object; returns (address, size).
pub fn mem_map(h: Handle) -> Result<(*mut u8, u64)> {
    check(syscall(nr::MEM_MAP, h.0, 0, 0, 0, 0)).map(|(a, s)| (a as *mut u8, s))
}

pub fn mem_phys(h: Handle, page: u64) -> Result<u64> {
    check(syscall(nr::MEM_PHYS, h.0, page, 0, 0, 0)).map(|(p, _)| p)
}

/// DMA-able memory: mapped, physically contiguous, with its bus address.
pub struct DmaBuffer {
    pub handle: Handle,
    pub virt: *mut u8,
    pub phys: u64,
    pub size: usize,
}

impl DmaBuffer {
    pub fn new(size: usize) -> Result<DmaBuffer> {
        let handle = mem_create(size as u64, true)?;
        let (virt, mapped) = mem_map(handle)?;
        let phys = mem_phys(handle, 0)?;
        Ok(DmaBuffer { handle, virt, phys, size: mapped as usize })
    }
    pub fn slice(&self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.virt, self.size) }
    }
}

pub fn irq_ack(h: Handle) -> Result<u64> {
    check(syscall(nr::IRQ_ACK, h.0, 0, 0, 0, 0)).map(|(v, _)| v)
}

// ------------------------------------------------------------------------ PCI

pub mod pci {
    use super::*;

    pub fn read(dev: Handle, off: u16, size: u8) -> Result<u32> {
        check(syscall(nr::PCI_READ, dev.0, off as u64, size as u64, 0, 0)).map(|(v, _)| v as u32)
    }
    pub fn write(dev: Handle, off: u16, size: u8, value: u32) -> Result<()> {
        check(syscall(nr::PCI_WRITE, dev.0, off as u64, size as u64, value as u64, 0)).map(|_| ())
    }
    /// A BAR as a mappable memory object, with its size.
    pub fn bar(dev: Handle, index: u8) -> Result<(Handle, u64)> {
        check(syscall(nr::PCI_BAR, dev.0, index as u64, 0, 0, 0)).map(|(h, s)| (Handle(h), s))
    }
    /// An interrupt handle for MSI-X table entry `index`.
    pub fn irq(dev: Handle, index: u16) -> Result<Handle> {
        check(syscall(nr::PCI_IRQ, dev.0, index as u64, 0, 0, 0)).map(|(h, _)| Handle(h))
    }
    /// (vendor, device, class, subclass)
    pub fn info(dev: Handle) -> Result<(u16, u16, u8, u8)> {
        let (id, cls) = check(syscall(nr::PCI_INFO, dev.0, 0, 0, 0, 0))?;
        Ok(((id >> 16) as u16, id as u16, (cls >> 8) as u8, cls as u8))
    }
}

// ------------------------------------------------------------------ I/O ports

/// I/O ports a handle grants (offsets are relative to its range).
pub mod io {
    use super::*;

    pub fn inb(h: Handle, offset: u16) -> Result<u8> {
        check(syscall(nr::IO_IN, h.0, offset as u64, 1, 0, 0)).map(|(v, _)| v as u8)
    }
    pub fn outb(h: Handle, offset: u16, v: u8) -> Result<()> {
        check(syscall(nr::IO_OUT, h.0, offset as u64, 1, v as u64, 0)).map(|_| ())
    }
}

// ------------------------------------------------------------------- logging

struct LogWriter {
    buf: [u8; 512],
    len: usize,
}

impl fmt::Write for LogWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len == self.buf.len() {
                log(core::str::from_utf8(&self.buf[..self.len]).unwrap_or(""));
                self.len = 0;
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let mut w = LogWriter { buf: [0; 512], len: 0 };
    let _ = fmt::Write::write_fmt(&mut w, args);
    // Never split a UTF-8 sequence: back off to a char boundary.
    let mut end = w.len;
    while end > 0 && core::str::from_utf8(&w.buf[..end]).is_err() {
        end -= 1;
    }
    log(core::str::from_utf8(&w.buf[..end]).unwrap_or(""));
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => { $crate::_print(format_args!($($arg)*)) };
}

// ------------------------------------------------------------------ bootstrap

/// The named capabilities and configuration a server was started with.
pub struct Bootstrap {
    handles: Vec<(String, Handle)>,
    config: Vec<(String, Vec<u8>)>,
}

impl Bootstrap {
    fn read(ch: Handle) -> Bootstrap {
        let (data, handles) = recv(ch).unwrap_or_default();
        ch.close();
        let mut names = Vec::new();
        let mut config = Vec::new();
        if let Some(r) = proto::Reader::new(&data) {
            let mut key: Option<String> = None;
            for (tag, value) in r.fields() {
                match tag {
                    proto::bootstrap::HANDLE => names.push(String::from_utf8_lossy(value).into_owned()),
                    proto::bootstrap::CONFIG_KEY => key = Some(String::from_utf8_lossy(value).into_owned()),
                    proto::bootstrap::CONFIG_VALUE => {
                        if let Some(k) = key.take() {
                            config.push((k, value.to_vec()));
                        }
                    }
                    _ => {}
                }
            }
        }
        Bootstrap { handles: names.into_iter().zip(handles).collect(), config }
    }

    pub fn take(&mut self, name: &str) -> Option<Handle> {
        let i = self.handles.iter().position(|(n, _)| n == name)?;
        Some(self.handles.remove(i).1)
    }

    pub fn config(&self, name: &str) -> Option<&[u8]> {
        self.config.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_slice())
    }

    pub fn config_str(&self, name: &str) -> Option<&str> {
        core::str::from_utf8(self.config(name)?).ok()
    }
}

// -------------------------------------------------------------- entry, heap

unsafe extern "Rust" {
    fn atrium_main(boot: Bootstrap);
}

/// Declares the server's entry function: `rt::entry!(main);`
#[macro_export]
macro_rules! entry {
    ($f:path) => {
        #[unsafe(no_mangle)]
        fn atrium_main(boot: $crate::Bootstrap) {
            $f(boot)
        }
    };
}

#[unsafe(no_mangle)]
extern "sysv64" fn _start(bootstrap: u64) -> ! {
    let boot = Bootstrap::read(Handle(bootstrap));
    unsafe { atrium_main(boot) };
    exit(0)
}

struct UserAllocator {
    lock: AtomicBool,
    heap: core::cell::UnsafeCell<heap::Heap>,
}

unsafe impl Sync for UserAllocator {}

#[global_allocator]
static ALLOC: UserAllocator =
    UserAllocator { lock: AtomicBool::new(false), heap: core::cell::UnsafeCell::new(heap::Heap::empty()) };

unsafe impl core::alloc::GlobalAlloc for UserAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        while self.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        let heap = unsafe { &mut *self.heap.get() };
        let mut p = heap.alloc(layout);
        if p.is_null() {
            let grow = (layout.size() + layout.align() + 4096).max(4 << 20) as u64;
            if let Ok(h) = mem_create(grow, false) {
                if let Ok((addr, size)) = mem_map(h) {
                    unsafe { heap.add_region(addr as usize, size as usize) };
                    p = heap.alloc(layout);
                }
            }
        }
        self.lock.store(false, Ordering::Release);
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        while self.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        unsafe { (*self.heap.get()).dealloc(ptr, layout) };
        self.lock.store(false, Ordering::Release);
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    _print(format_args!("panic: {info}"));
    exit(101)
}
