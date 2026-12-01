//! An address-ordered free-list heap with coalescing, shared by Keel and the
//! user-space runtime.
//!
//! Every block is a multiple of 16 bytes and 16-byte aligned, so splitting a
//! free block always leaves remainders that can hold a free-list header.
#![no_std]

use core::alloc::Layout;
use core::ptr::{self, NonNull};

const UNIT: usize = 16;

struct FreeBlock {
    size: usize,
    next: Option<NonNull<FreeBlock>>,
}

pub struct Heap {
    head: Option<NonNull<FreeBlock>>,
    pub bytes_total: usize,
    pub bytes_used: usize,
}

// SAFETY: the heap is only used behind a lock.
unsafe impl Send for Heap {}

fn round_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}

impl Heap {
    pub const fn empty() -> Self {
        Heap { head: None, bytes_total: 0, bytes_used: 0 }
    }

    /// Donates `[start, start + size)` to the heap.
    ///
    /// # Safety
    /// The range must be valid, writable, otherwise unused memory.
    pub unsafe fn add_region(&mut self, start: usize, size: usize) {
        let aligned = round_up(start, UNIT);
        let size = (size - (aligned - start)) & !(UNIT - 1);
        if size >= UNIT {
            self.bytes_total += size;
            unsafe { self.insert(aligned, size) };
        }
    }

    fn block_size(layout: &Layout) -> usize {
        round_up(layout.size().max(UNIT), UNIT)
    }

    pub fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let size = Self::block_size(&layout);
        let align = layout.align().max(UNIT);
        let mut prev: Option<NonNull<FreeBlock>> = None;
        let mut cur = self.head;
        while let Some(block) = cur {
            let addr = block.as_ptr() as usize;
            let (bsize, next) = unsafe { ((*block.as_ptr()).size, (*block.as_ptr()).next) };
            let start = round_up(addr, align);
            let end = start + size;
            if end <= addr + bsize {
                // Unlink, then give back the front and back remainders.
                match prev {
                    Some(p) => unsafe { (*p.as_ptr()).next = next },
                    None => self.head = next,
                }
                let front = start - addr;
                let back = addr + bsize - end;
                unsafe {
                    if front > 0 {
                        self.insert(addr, front);
                    }
                    if back > 0 {
                        self.insert(end, back);
                    }
                }
                self.bytes_used += size;
                return start as *mut u8;
            }
            prev = cur;
            cur = next;
        }
        ptr::null_mut()
    }

    /// # Safety
    /// `ptr` must come from `alloc` with the same layout.
    pub unsafe fn dealloc(&mut self, ptr: *mut u8, layout: Layout) {
        let size = Self::block_size(&layout);
        self.bytes_used -= size;
        unsafe { self.insert(ptr as usize, size) };
    }

    /// Inserts a free block in address order, merging with neighbours.
    unsafe fn insert(&mut self, addr: usize, size: usize) {
        let mut prev: Option<NonNull<FreeBlock>> = None;
        let mut cur = self.head;
        while let Some(b) = cur {
            if b.as_ptr() as usize > addr {
                break;
            }
            prev = cur;
            cur = unsafe { (*b.as_ptr()).next };
        }
        let node = addr as *mut FreeBlock;
        unsafe { node.write(FreeBlock { size, next: cur }) };
        let node = unsafe { NonNull::new_unchecked(node) };
        // Merge with the following block.
        if let Some(next) = cur {
            if addr + size == next.as_ptr() as usize {
                unsafe {
                    (*node.as_ptr()).size += (*next.as_ptr()).size;
                    (*node.as_ptr()).next = (*next.as_ptr()).next;
                }
            }
        }
        // Merge with (or link from) the preceding block.
        match prev {
            Some(p) => unsafe {
                let p_end = p.as_ptr() as usize + (*p.as_ptr()).size;
                if p_end == addr {
                    (*p.as_ptr()).size += (*node.as_ptr()).size;
                    (*p.as_ptr()).next = (*node.as_ptr()).next;
                } else {
                    (*p.as_ptr()).next = Some(node);
                }
            },
            None => self.head = Some(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn arena(size: usize) -> (Vec<u128>, Heap) {
        let mut mem = std::vec![0u128; size / 16];
        let mut h = Heap::empty();
        unsafe { h.add_region(mem.as_mut_ptr() as usize, size) };
        (mem, h)
    }

    #[test]
    fn alloc_free_coalesces_back_to_one_block() {
        let (_mem, mut h) = arena(64 * 1024);
        let layouts = [Layout::from_size_align(24, 8).unwrap(), Layout::from_size_align(1000, 64).unwrap()];
        let mut ptrs = Vec::new();
        for i in 0..40 {
            let l = layouts[i % 2];
            let p = h.alloc(l);
            assert!(!p.is_null());
            assert_eq!(p as usize % l.align(), 0);
            ptrs.push((p, l));
        }
        assert!(h.bytes_used > 0);
        for (p, l) in ptrs.into_iter().rev() {
            unsafe { h.dealloc(p, l) };
        }
        assert_eq!(h.bytes_used, 0);
        // Everything coalesced: a single allocation of nearly the whole arena fits.
        let big = Layout::from_size_align(64 * 1024 - 16, 16).unwrap();
        assert!(!h.alloc(big).is_null());
    }

    #[test]
    fn exhaustion_returns_null() {
        let (_mem, mut h) = arena(4096);
        assert!(h.alloc(Layout::from_size_align(8192, 16).unwrap()).is_null());
    }
}
