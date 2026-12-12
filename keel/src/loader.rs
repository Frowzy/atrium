//! Loads user-space servers from the boot bundle into new processes.

use crate::object::{Handle, MemoryObject, Message, Object, channel_pair, rights};
use crate::process::{Process, USER_TOP};
use crate::sched;
use alloc::sync::Arc;
use alloc::vec::Vec;
use bootinfo::BootInfo;
use elf::Elf;

const STACK_TOP: u64 = 0x0000_7FFF_FFFF_0000;
const STACK_SIZE: u64 = 512 * 1024;

pub struct BundleEntry {
    pub name: &'static str,
    pub data: &'static [u8],
}

/// Parses the boot bundle written by `cargo xtask build`.
pub fn bundle(info: &BootInfo) -> Vec<BundleEntry> {
    let mut out = Vec::new();
    if info.bundle_size < 12 {
        return out;
    }
    let base = crate::mem::phys_to_virt(info.bundle_phys) as *const u8;
    let all: &'static [u8] = unsafe { core::slice::from_raw_parts(base, info.bundle_size as usize) };
    if &all[0..8] != b"ATRBUNDL" {
        crate::kprintln!("boot bundle has a bad magic number");
        return out;
    }
    let count = u32::from_le_bytes(all[8..12].try_into().unwrap()) as usize;
    for i in 0..count {
        let e = 12 + i * 24;
        let Some(entry) = all.get(e..e + 24) else { break };
        let name_len = entry[..16].iter().position(|&b| b == 0).unwrap_or(16);
        let Ok(name) = core::str::from_utf8(&entry[..name_len]) else { continue };
        let off = u32::from_le_bytes(entry[16..20].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(entry[20..24].try_into().unwrap()) as usize;
        if let Some(data) = all.get(off..off + size) {
            out.push(BundleEntry { name, data });
        }
    }
    out
}

/// Creates a process from an ELF image and starts it. The process receives
/// one bootstrap channel carrying `handles` (by name) and `config` blobs.
pub fn spawn(
    name: &str,
    image: &[u8],
    handles: Vec<(&str, Handle)>,
    config: Vec<(&str, Vec<u8>)>,
    may_load_code: bool,
) -> Result<Arc<Process>, &'static str> {
    let elf = Elf::parse(image).map_err(|_| "not a valid x86-64 ELF executable")?;
    let process = Process::new(name);
    process.may_load_code.store(may_load_code, core::sync::atomic::Ordering::SeqCst);

    for seg in elf.load_segments() {
        let start = seg.vaddr & !0xFFF;
        let end = (seg.vaddr + seg.memsz).div_ceil(4096) * 4096;
        if start < 0x1000 || end > USER_TOP {
            return Err("segment outside the user half");
        }
        let mem = MemoryObject::allocate(end - start, false).map_err(|_| "out of memory")?;
        let data = elf.segment_data(&seg).map_err(|_| "segment out of bounds")?;
        let mut copied = 0usize;
        while copied < data.len() {
            let off = (seg.vaddr - start) as usize + copied;
            let page = mem.pages[off / 4096];
            let in_page = off % 4096;
            let n = (4096 - in_page).min(data.len() - copied);
            let dst = (crate::mem::phys_to_virt(page) as usize + in_page) as *mut u8;
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(copied), dst, n) };
            copied += n;
        }
        process.map_at(start, &mem, seg.writable(), seg.executable()).map_err(|_| "cannot map segment")?;
    }

    let stack = MemoryObject::allocate(STACK_SIZE, false).map_err(|_| "out of memory for the stack")?;
    process.map_at(STACK_TOP - STACK_SIZE, &stack, true, false).map_err(|_| "cannot map the stack")?;

    // Bootstrap message: handle names in attachment order, then config blobs.
    let mut w = proto::Writer::new(proto::bootstrap::KIND);
    let mut attached = Vec::new();
    for (hname, h) in handles {
        w = w.str(proto::bootstrap::HANDLE, hname);
        attached.push(h);
    }
    for (key, value) in config {
        w = w.str(proto::bootstrap::CONFIG_KEY, key).bytes(proto::bootstrap::CONFIG_VALUE, &value);
    }
    let (ours, theirs) = channel_pair();
    ours.send(Message { data: w.finish(), handles: attached }).map_err(|_| "bootstrap send failed")?;
    drop(ours);
    let boot_handle = process.handles.lock().insert(Handle::new(Object::Channel(theirs), rights::ALL));

    process.live_threads.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    // rsp = top - 8: as if `call` had pushed a return address.
    let thread = sched::create_user(process.clone(), name, elf.entry(), STACK_TOP - 8, boot_handle);
    sched::start(thread);
    Ok(process)
}
