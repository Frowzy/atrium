//! Kernel objects reachable through handles: channels, memory, interrupts and
//! devices. A process can only touch objects it holds a handle to; there is no
//! global namespace of any kind.

use crate::mem::paging::Cache;
use crate::sched::{self, Thread};
use crate::sync::SpinLock;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub mod rights {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const MAP: u32 = 4;
    pub const TRANSFER: u32 = 8;
    /// May learn physical addresses (device drivers doing DMA).
    pub const DMA: u32 = 16;
    pub const ALL: u32 = READ | WRITE | MAP | TRANSFER;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i64)]
pub enum Error {
    BadHandle = -1,
    WrongType = -2,
    AccessDenied = -3,
    ShouldWait = -4,
    PeerClosed = -5,
    BufferTooSmall = -6,
    InvalidArgs = -7,
    NoMemory = -8,
    TimedOut = -9,
    NotFound = -10,
    NotSupported = -11,
}

#[derive(Clone)]
pub enum Object {
    Channel(Arc<ChannelEnd>),
    Memory(Arc<MemoryObject>),
    Interrupt(Arc<Interrupt>),
    Device(Arc<crate::pci::PciDevice>),
    /// A range of I/O ports (the PS/2 controller's, say): IO_IN and IO_OUT
    /// may touch only these.
    IoPorts { base: u16, len: u16 },
    /// The right to start new processes from one image in the boot bundle
    /// (the skill runner), each with only the channel it is handed.
    Launcher { name: &'static str, image: &'static [u8] },
}

#[derive(Clone)]
pub struct Handle {
    pub object: Object,
    pub rights: u32,
}

impl Handle {
    pub fn new(object: Object, rights: u32) -> Self {
        Handle { object, rights }
    }
}

#[derive(Default)]
pub struct HandleTable {
    slots: Vec<Option<Handle>>,
}

impl HandleTable {
    /// Inserts a handle; handle values start at 1 (0 is never valid).
    pub fn insert(&mut self, h: Handle) -> u64 {
        if let Some(i) = self.slots.iter().position(Option::is_none) {
            self.slots[i] = Some(h);
            return i as u64 + 1;
        }
        self.slots.push(Some(h));
        self.slots.len() as u64
    }

    pub fn get(&self, id: u64) -> Result<&Handle, Error> {
        let i = id.checked_sub(1).ok_or(Error::BadHandle)? as usize;
        self.slots.get(i).and_then(Option::as_ref).ok_or(Error::BadHandle)
    }

    pub fn remove(&mut self, id: u64) -> Result<Handle, Error> {
        let i = id.checked_sub(1).ok_or(Error::BadHandle)? as usize;
        self.slots.get_mut(i).and_then(Option::take).ok_or(Error::BadHandle)
    }

    pub fn clear(&mut self) {
        self.slots.clear();
    }
}

/// Threads waiting for an object to change state.
pub struct WaitQueue {
    threads: SpinLock<Vec<Arc<Thread>>>,
}

impl WaitQueue {
    pub const fn new() -> Self {
        WaitQueue { threads: SpinLock::new(Vec::new()) }
    }
    pub fn add(&self, t: &Arc<Thread>) {
        let mut v = self.threads.lock();
        if !v.iter().any(|x| Arc::ptr_eq(x, t)) {
            v.push(t.clone());
        }
    }
    pub fn remove(&self, t: &Arc<Thread>) {
        self.threads.lock().retain(|x| !Arc::ptr_eq(x, t));
    }
    pub fn wake_all(&self) {
        let waiters = core::mem::take(&mut *self.threads.lock());
        for t in &waiters {
            sched::wake(t);
        }
    }
}

// ------------------------------------------------------------------ channels

pub const MAX_MESSAGE: usize = 2 * 1024 * 1024;
pub const MAX_HANDLES: usize = 16;
const MAX_QUEUE: usize = 4096;

pub struct Message {
    pub data: Vec<u8>,
    pub handles: Vec<Handle>,
}

pub struct ChannelEnd {
    queue: SpinLock<VecDeque<Message>>,
    peer: SpinLock<Weak<ChannelEnd>>,
    peer_closed: AtomicBool,
    pub waiters: WaitQueue,
}

pub fn channel_pair() -> (Arc<ChannelEnd>, Arc<ChannelEnd>) {
    let make = || {
        Arc::new(ChannelEnd {
            queue: SpinLock::new(VecDeque::new()),
            peer: SpinLock::new(Weak::new()),
            peer_closed: AtomicBool::new(false),
            waiters: WaitQueue::new(),
        })
    };
    let (a, b) = (make(), make());
    *a.peer.lock() = Arc::downgrade(&b);
    *b.peer.lock() = Arc::downgrade(&a);
    (a, b)
}

impl ChannelEnd {
    pub fn send(&self, msg: Message) -> Result<(), Error> {
        let peer = self.peer.lock().upgrade().ok_or(Error::PeerClosed)?;
        {
            let mut q = peer.queue.lock();
            if q.len() >= MAX_QUEUE {
                return Err(Error::ShouldWait);
            }
            q.push_back(msg);
        }
        peer.waiters.wake_all();
        Ok(())
    }

    pub fn readable(&self) -> bool {
        !self.queue.lock().is_empty() || self.peer_closed.load(Ordering::SeqCst)
    }

    /// Pops a message if it fits the caller's buffers; otherwise reports the
    /// sizes needed (data, handles) and leaves it queued.
    pub fn recv(&self, max_data: usize, max_handles: usize) -> Result<Message, (Error, usize, usize)> {
        let mut q = self.queue.lock();
        match q.front() {
            None if self.peer_closed.load(Ordering::SeqCst) => Err((Error::PeerClosed, 0, 0)),
            None => Err((Error::ShouldWait, 0, 0)),
            Some(m) if m.data.len() > max_data || m.handles.len() > max_handles => {
                Err((Error::BufferTooSmall, m.data.len(), m.handles.len()))
            }
            Some(_) => Ok(q.pop_front().unwrap()),
        }
    }
}

impl Drop for ChannelEnd {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.lock().upgrade() {
            peer.peer_closed.store(true, Ordering::SeqCst);
            peer.waiters.wake_all();
        }
    }
}

// -------------------------------------------------------------------- memory

pub struct MemoryObject {
    pub pages: Vec<u64>,
    pub size: u64,
    /// Frames belong to this object (freed on drop); false for device memory.
    pub owned: bool,
    pub contiguous: bool,
    pub cache: Cache,
}

impl MemoryObject {
    pub fn allocate(size: u64, contiguous: bool) -> Result<Arc<Self>, Error> {
        let count = size.div_ceil(4096).max(1);
        if count > (1 << 18) {
            return Err(Error::InvalidArgs); // 1 GiB cap per object in M0
        }
        let mut pages = Vec::with_capacity(count as usize);
        if contiguous {
            let base = crate::mem::alloc_frames(count, 1).ok_or(Error::NoMemory)?;
            pages.extend((0..count).map(|i| base + i * 4096));
        } else {
            for _ in 0..count {
                match crate::mem::alloc_frame() {
                    Some(p) => pages.push(p),
                    None => {
                        for p in pages {
                            crate::mem::free_frame(p);
                        }
                        return Err(Error::NoMemory);
                    }
                }
            }
        }
        for &p in &pages {
            unsafe { core::ptr::write_bytes(crate::mem::phys_to_virt(p) as *mut u8, 0, 4096) };
        }
        Ok(Arc::new(MemoryObject { pages, size: count * 4096, owned: true, contiguous, cache: Cache::WriteBack }))
    }

    pub fn device(phys: u64, size: u64, cache: Cache) -> Arc<Self> {
        let base = phys & !0xFFF;
        let count = (phys + size).div_ceil(4096) - base / 4096;
        let pages = (0..count).map(|i| base + i * 4096).collect();
        Arc::new(MemoryObject { pages, size: count * 4096, owned: false, contiguous: true, cache })
    }

    /// Wraps physical frames (e.g. the boot bundle) without taking ownership.
    pub fn borrowed(phys: u64, size: u64) -> Arc<Self> {
        let mut m = Self::device(phys, size, Cache::WriteBack);
        Arc::get_mut(&mut m).unwrap().owned = false;
        m
    }
}

impl Drop for MemoryObject {
    fn drop(&mut self) {
        if self.owned {
            for &p in &self.pages {
                crate::mem::free_frame(p);
            }
        }
    }
}

// ---------------------------------------------------------------- interrupts

pub struct Interrupt {
    pub vector: u8,
    pending: AtomicU64,
    pub waiters: WaitQueue,
}

impl Interrupt {
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst) > 0
    }
    pub fn ack(&self) -> u64 {
        self.pending.swap(0, Ordering::SeqCst)
    }
}

const FIRST_DEVICE_VECTOR: usize = 0x30;
const LAST_DEVICE_VECTOR: usize = 0xEF;

static IRQS: SpinLock<[Option<Arc<Interrupt>>; 256]> = SpinLock::new([const { None }; 256]);

pub fn allocate_interrupt() -> Result<Arc<Interrupt>, Error> {
    let mut table = IRQS.lock();
    for v in FIRST_DEVICE_VECTOR..=LAST_DEVICE_VECTOR {
        if table[v].is_none() {
            let irq = Arc::new(Interrupt { vector: v as u8, pending: AtomicU64::new(0), waiters: WaitQueue::new() });
            table[v] = Some(irq.clone());
            return Ok(irq);
        }
    }
    Err(Error::NoMemory)
}

/// Called from the trap handler for device vectors.
pub fn fire(vector: u8) {
    let irq = IRQS.lock()[vector as usize].clone();
    if let Some(irq) = irq {
        irq.pending.fetch_add(1, Ordering::SeqCst);
        irq.waiters.wake_all();
    }
}

pub fn is_device_vector(v: u64) -> bool {
    (FIRST_DEVICE_VECTOR as u64..=LAST_DEVICE_VECTOR as u64).contains(&v)
}

// ------------------------------------------------------------------- waiting

impl Object {
    pub fn ready(&self) -> Result<bool, Error> {
        match self {
            Object::Channel(c) => Ok(c.readable()),
            Object::Interrupt(i) => Ok(i.pending()),
            _ => Err(Error::NotSupported),
        }
    }

    pub fn wait_queue(&self) -> Option<&WaitQueue> {
        match self {
            Object::Channel(c) => Some(&c.waiters),
            Object::Interrupt(i) => Some(&i.waiters),
            _ => None,
        }
    }
}
