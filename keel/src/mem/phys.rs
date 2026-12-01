//! Physical page-frame allocator: one bit per 4 KiB page (1 = in use).

use super::phys_to_virt;
use bootinfo::{BootInfo, PAGE_SIZE, region};

/// Memory below 1 MiB is kept back for real-mode trampolines and firmware
/// quirks; it is never handed out by `alloc`.
const LOW_RESERVE: u64 = 1 << 20;

pub struct FrameAllocator {
    bitmap: &'static mut [u64],
    pages: u64,
    free: u64,
    total_usable: u64,
    hint: usize,
}

impl FrameAllocator {
    pub fn new(info: &BootInfo) -> Option<Self> {
        // Track every region that is, or may later become, plain RAM.
        let trackable = |k: u32| {
            matches!(
                k,
                region::USABLE
                    | region::LOADER_RECLAIMABLE
                    | region::BOOT_DATA
                    | region::BOOT_PAGE_TABLES
                    | region::ACPI_RECLAIMABLE
                    | region::KERNEL_IMAGE
            )
        };
        let top = info.regions().iter().filter(|r| trackable(r.kind)).map(|r| r.end()).max()?;
        let pages = top / PAGE_SIZE;
        let words = pages.div_ceil(64) as usize;
        let bitmap_bytes = (words * 8) as u64;
        let bitmap_pages = bitmap_bytes.div_ceil(PAGE_SIZE);

        // Place the bitmap in the first usable region (above 1 MiB) with room.
        let home = info.regions().iter().find_map(|r| {
            if r.kind != region::USABLE {
                return None;
            }
            let start = r.base.max(LOW_RESERVE);
            (start + bitmap_pages * PAGE_SIZE <= r.end()).then_some(start)
        })?;
        let bitmap = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(home) as *mut u64, words) };
        bitmap.fill(u64::MAX);

        let mut fa = FrameAllocator { bitmap, pages, free: 0, total_usable: 0, hint: 0 };
        for r in info.regions().iter().filter(|r| r.kind == region::USABLE) {
            fa.release_range(r.base.max(LOW_RESERVE), r.end());
            fa.total_usable += r.pages * PAGE_SIZE;
        }
        fa.claim_range(home, home + bitmap_pages * PAGE_SIZE);
        Some(fa)
    }

    fn set(&mut self, page: u64, used: bool) {
        let (w, b) = ((page / 64) as usize, page % 64);
        let was_used = self.bitmap[w] & (1 << b) != 0;
        if used && !was_used {
            self.bitmap[w] |= 1 << b;
            self.free -= 1;
        } else if !used && was_used {
            self.bitmap[w] &= !(1 << b);
            self.free += 1;
        }
    }

    fn is_used(&self, page: u64) -> bool {
        self.bitmap[(page / 64) as usize] & (1 << (page % 64)) != 0
    }

    /// Marks `[start, end)` free (page-aligned inward).
    pub fn release_range(&mut self, start: u64, end: u64) {
        let first = start.div_ceil(PAGE_SIZE);
        let last = (end / PAGE_SIZE).min(self.pages);
        for p in first..last {
            self.set(p, false);
        }
    }

    /// Marks `[start, end)` used (page-aligned outward).
    pub fn claim_range(&mut self, start: u64, end: u64) {
        let first = start / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE).min(self.pages);
        for p in first..last {
            self.set(p, true);
        }
    }

    /// One page, or `None` when memory is exhausted.
    pub fn alloc(&mut self) -> Option<u64> {
        let words = self.bitmap.len();
        for i in 0..words {
            let w = (self.hint + i) % words;
            if self.bitmap[w] != u64::MAX {
                let bit = (!self.bitmap[w]).trailing_zeros() as u64;
                let page = w as u64 * 64 + bit;
                if page >= self.pages {
                    continue;
                }
                self.set(page, true);
                self.hint = w;
                return Some(page * PAGE_SIZE);
            }
        }
        None
    }

    /// `count` physically contiguous pages aligned to `align_pages`.
    pub fn alloc_contiguous(&mut self, count: u64, align_pages: u64) -> Option<u64> {
        let align = align_pages.max(1);
        let mut start = (LOW_RESERVE / PAGE_SIZE).div_ceil(align) * align;
        while start + count <= self.pages {
            match (start..start + count).find(|&p| self.is_used(p)) {
                Some(used) => start = (used + 1).div_ceil(align) * align,
                None => {
                    for p in start..start + count {
                        self.set(p, true);
                    }
                    return Some(start * PAGE_SIZE);
                }
            }
        }
        None
    }

    pub fn free(&mut self, addr: u64) {
        self.set(addr / PAGE_SIZE, false);
    }

    pub fn free_bytes(&self) -> u64 {
        self.free * PAGE_SIZE
    }

    pub fn usable_bytes(&self) -> u64 {
        self.total_usable
    }
}
