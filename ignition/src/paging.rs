//! Builds the temporary page tables Keel starts on:
//!
//! * identity map of low physical memory (so Ignition survives the CR3 switch),
//! * direct map of all physical memory at `DIRECT_MAP_BASE`,
//! * the kernel image at `KERNEL_VIRT_BASE` with per-segment permissions.
//!
//! Keel replaces these tables early with its own strict W^X set.

use bootinfo::PAGE_SIZE;

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const HUGE: u64 = 1 << 7;
pub const NO_EXECUTE: u64 = 1 << 63;

const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const GIB: u64 = 1 << 30;
const MIB2: u64 = 2 << 20;

/// Allocates one zeroed, identity-mapped 4 KiB page for a page table.
pub trait TableAllocator {
    fn alloc_table(&mut self) -> Option<u64>;
}

pub struct PageTables<'a, A: TableAllocator> {
    pub pml4: u64,
    alloc: &'a mut A,
    nx: bool,
}

fn table(phys: u64) -> &'static mut [u64; 512] {
    // SAFETY: firmware identity-maps all memory and table pages come from
    // `TableAllocator`, which hands out exclusive, zeroed pages.
    unsafe { &mut *(phys as *mut [u64; 512]) }
}

impl<'a, A: TableAllocator> PageTables<'a, A> {
    pub fn new(alloc: &'a mut A, nx: bool) -> Option<Self> {
        let pml4 = alloc.alloc_table()?;
        Some(PageTables { pml4, alloc, nx })
    }

    fn next_level(&mut self, parent: u64, index: usize) -> Option<u64> {
        let entry = &mut table(parent)[index];
        if *entry & PRESENT == 0 {
            let child = self.alloc.alloc_table()?;
            *entry = child | PRESENT | WRITABLE;
        } else if *entry & HUGE != 0 {
            return None; // already mapped by a large page
        }
        Some(*entry & ADDR_MASK)
    }

    fn leaf_flags(&self, writable: bool, executable: bool) -> u64 {
        let mut f = PRESENT;
        if writable {
            f |= WRITABLE;
        }
        if !executable && self.nx {
            f |= NO_EXECUTE;
        }
        f
    }

    /// Maps one 4 KiB page.
    pub fn map_4k(&mut self, virt: u64, phys: u64, writable: bool, executable: bool) -> Option<()> {
        let flags = self.leaf_flags(writable, executable);
        let pdpt = self.next_level(self.pml4, pml4_index(virt))?;
        let pd = self.next_level(pdpt, pdpt_index(virt))?;
        let pt = self.next_level(pd, pd_index(virt))?;
        table(pt)[pt_index(virt)] = (phys & ADDR_MASK) | flags;
        Some(())
    }

    fn map_2m(&mut self, virt: u64, phys: u64, writable: bool, executable: bool) -> Option<()> {
        let flags = self.leaf_flags(writable, executable) | HUGE;
        let pdpt = self.next_level(self.pml4, pml4_index(virt))?;
        let pd = self.next_level(pdpt, pdpt_index(virt))?;
        table(pd)[pd_index(virt)] = (phys & ADDR_MASK) | flags;
        Some(())
    }

    fn map_1g(&mut self, virt: u64, phys: u64, writable: bool, executable: bool) -> Option<()> {
        let flags = self.leaf_flags(writable, executable) | HUGE;
        let pdpt = self.next_level(self.pml4, pml4_index(virt))?;
        table(pdpt)[pdpt_index(virt)] = (phys & ADDR_MASK) | flags;
        Some(())
    }

    /// Maps physical `[0, limit)` at `virt_base` (`limit` rounded up to 1 GiB).
    ///
    /// The first 2 MiB use 4 KiB pages and the rest of the first GiB uses
    /// 2 MiB pages, so no large page straddles the fine-grained firmware
    /// memory-type ranges in low memory. Everything above uses 1 GiB pages
    /// when the CPU has them.
    pub fn map_physical(&mut self, virt_base: u64, limit: u64, huge_1g: bool) -> Option<()> {
        let gibs = limit.div_ceil(GIB);
        for g in 0..gibs {
            let phys = g * GIB;
            if g > 0 && huge_1g {
                self.map_1g(virt_base + phys, phys, true, true)?;
                continue;
            }
            for m in 0..512u64 {
                let p = phys + m * MIB2;
                if p == 0 {
                    for k in 0..512u64 {
                        let q = k * PAGE_SIZE;
                        self.map_4k(virt_base + q, q, true, true)?;
                    }
                } else {
                    self.map_2m(virt_base + p, p, true, true)?;
                }
            }
        }
        Some(())
    }
}

fn pml4_index(v: u64) -> usize {
    ((v >> 39) & 0x1ff) as usize
}
fn pdpt_index(v: u64) -> usize {
    ((v >> 30) & 0x1ff) as usize
}
fn pd_index(v: u64) -> usize {
    ((v >> 21) & 0x1ff) as usize
}
fn pt_index(v: u64) -> usize {
    ((v >> 12) & 0x1ff) as usize
}
