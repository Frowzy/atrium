//! Physical memory, the direct map, and the kernel heap.

pub mod heap;
pub mod paging;
pub mod phys;

use crate::sync::SpinLock;
use bootinfo::{BootInfo, DIRECT_MAP_BASE};

pub static FRAMES: SpinLock<Option<phys::FrameAllocator>> = SpinLock::new(None);
pub static HEAP: SpinLock<heap::Heap> = SpinLock::new(heap::Heap::empty());

#[global_allocator]
static ALLOCATOR: heap::KernelAllocator = heap::KernelAllocator;

pub const fn phys_to_virt(phys: u64) -> u64 {
    DIRECT_MAP_BASE + phys
}

/// Brings up the frame allocator and an initial heap.
pub fn init(info: &BootInfo) {
    let mut frames = phys::FrameAllocator::new(info).expect("no usable memory for the frame bitmap");
    let usable = frames.usable_bytes();
    // Initial heap: 1/16 of RAM, between 16 and 64 MiB.
    let heap_bytes = (usable / 16).clamp(16 << 20, 64 << 20);
    let pages = heap_bytes / 4096;
    let phys = frames.alloc_contiguous(pages, 1).expect("no contiguous memory for the kernel heap");
    unsafe { HEAP.lock().add_region(phys_to_virt(phys) as usize, heap_bytes as usize) };
    *FRAMES.lock() = Some(frames);
}

pub fn alloc_frame() -> Option<u64> {
    FRAMES.lock().as_mut()?.alloc()
}

pub fn alloc_frames(count: u64, align_pages: u64) -> Option<u64> {
    FRAMES.lock().as_mut()?.alloc_contiguous(count, align_pages)
}

pub fn free_frame(phys: u64) {
    if let Some(f) = FRAMES.lock().as_mut() {
        f.free(phys);
    }
}

pub struct Stats {
    pub usable: u64,
    pub free: u64,
    pub heap_total: usize,
    pub heap_used: usize,
}

pub fn stats() -> Stats {
    let (usable, free) = FRAMES.lock().as_ref().map_or((0, 0), |f| (f.usable_bytes(), f.free_bytes()));
    let heap = HEAP.lock();
    Stats { usable, free, heap_total: heap.bytes_total, heap_used: heap.bytes_used }
}
