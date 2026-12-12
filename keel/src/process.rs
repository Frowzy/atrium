//! Processes: an address space, a handle table, mappings and threads.

use crate::mem::paging::{AddressSpace, NO_EXECUTE, USER, WRITABLE};
use crate::object::{Error, HandleTable, MemoryObject};
use crate::sched::Thread;
use crate::sync::SpinLock;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Top of the user half (exclusive).
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;
/// Where `mem_map` places mappings.
const MAP_BASE: u64 = 0x0000_1000_0000_0000;

pub struct Process {
    pub pid: u64,
    pub name: String,
    pub space: SpinLock<AddressSpace>,
    pub handles: SpinLock<HandleTable>,
    pub live_threads: AtomicUsize,
    /// May map code it made (CODE_LOAD): only processes started to run
    /// generated code, such as Weft skills.
    pub may_load_code: core::sync::atomic::AtomicBool,
    next_map: AtomicU64,
    mappings: SpinLock<Vec<(u64, Arc<MemoryObject>)>>,
}

static NEXT_PID: AtomicU64 = AtomicU64::new(1);

impl Process {
    pub fn new(name: &str) -> Arc<Process> {
        Arc::new(Process {
            pid: NEXT_PID.fetch_add(1, Ordering::Relaxed),
            name: String::from(name),
            space: SpinLock::new(AddressSpace::new_user()),
            handles: SpinLock::new(HandleTable::default()),
            live_threads: AtomicUsize::new(0),
            may_load_code: core::sync::atomic::AtomicBool::new(false),
            next_map: AtomicU64::new(MAP_BASE),
            mappings: SpinLock::new(Vec::new()),
        })
    }

    /// Maps a memory object somewhere free in the user half.
    pub fn map(&self, mem: &Arc<MemoryObject>, writable: bool, executable: bool) -> Result<u64, Error> {
        let len = mem.pages.len() as u64 * 4096;
        // Leave an unmapped guard page after every mapping.
        let va = self.next_map.fetch_add(len + 4096, Ordering::SeqCst);
        if va + len > USER_TOP / 2 {
            return Err(Error::NoMemory);
        }
        self.map_at(va, mem, writable, executable)?;
        Ok(va)
    }

    pub fn map_at(&self, va: u64, mem: &Arc<MemoryObject>, writable: bool, executable: bool) -> Result<(), Error> {
        let mut flags = USER;
        if writable {
            flags |= WRITABLE;
        }
        if !executable {
            flags |= NO_EXECUTE;
        }
        let mut space = self.space.lock();
        for (i, &phys) in mem.pages.iter().enumerate() {
            space.map_page(va + i as u64 * 4096, phys, flags, mem.cache);
        }
        drop(space);
        self.mappings.lock().push((va, mem.clone()));
        Ok(())
    }

    /// Copies code into fresh pages mapped read+execute, never writable:
    /// the bytes the process wrote stay in their own (non-executable) pages.
    pub fn load_code(&self, code: &[u8]) -> Result<u64, Error> {
        if !self.may_load_code.load(Ordering::SeqCst) {
            return Err(Error::AccessDenied);
        }
        let mem = MemoryObject::allocate(code.len() as u64, false)?;
        for (i, chunk) in code.chunks(4096).enumerate() {
            let dst = crate::mem::phys_to_virt(mem.pages[i]) as *mut u8;
            unsafe {
                core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst, chunk.len());
                core::ptr::write_bytes(dst.add(chunk.len()), 0xCC, 4096 - chunk.len());
            }
        }
        self.map(&mem, false, true)
    }

    pub fn thread_exited(&self, _t: &Thread) {
        if self.live_threads.fetch_sub(1, Ordering::SeqCst) == 1 {
            crate::kprintln!("process {} ({}) exited", self.pid, self.name);
            // Closing handles notifies channel peers right away; memory and
            // page tables go when the last reference to the process drops.
            let handles = core::mem::take(&mut *self.handles.lock());
            drop(handles);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let mut space = self.space.lock();
        for (va, mem) in self.mappings.lock().drain(..) {
            for i in 0..mem.pages.len() as u64 {
                space.unmap(va + i * 4096);
            }
        }
        space.free_user_tables();
    }
}
