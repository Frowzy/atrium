//! The kernel's global allocator: the shared free-list heap behind a lock,
//! growing from the frame allocator.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

pub use heap::Heap;

/// The global allocator: a locked heap that grows from the frame allocator.
pub struct KernelAllocator;

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut heap = super::HEAP.lock();
        let p = heap.alloc(layout);
        if !p.is_null() {
            return p;
        }
        // Grow by at least 4 MiB of contiguous frames and retry.
        let need = (layout.size() + layout.align() + 4096).max(4 << 20);
        let pages = need.div_ceil(4096) as u64;
        if let Some(phys) = super::FRAMES.lock().as_mut().and_then(|f| f.alloc_contiguous(pages, 1)) {
            unsafe { heap.add_region(super::phys_to_virt(phys) as usize, (pages * 4096) as usize) };
            return heap.alloc(layout);
        }
        ptr::null_mut()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { super::HEAP.lock().dealloc(ptr, layout) }
    }
}
