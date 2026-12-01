//! Keel's page tables.
//!
//! The upper half (PML4 slots 256..512) is the kernel's and is shared by every
//! address space: the direct map of RAM (no-execute), MMIO windows mapped on
//! demand, and the kernel image mapped W^X from its linker sections. The lower
//! half belongs to one process.

use super::{alloc_frame, phys_to_virt};
use crate::sync::SpinLock;
use bootinfo::{BootInfo, DIRECT_MAP_BASE, PAGE_SIZE, region};

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const USER: u64 = 1 << 2;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const HUGE: u64 = 1 << 7;
pub const GLOBAL: u64 = 1 << 8;
pub const NO_EXECUTE: u64 = 1 << 63;
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

const SIZE_2M: u64 = 2 << 20;
const SIZE_1G: u64 = 1 << 30;

/// PAT layout programmed by [`init_pat`]: entry 1 (PWT) is write-combining,
/// entry 3 (PCD|PWT) is uncached.
pub const CACHE_WC: u64 = PWT;
pub const CACHE_UC: u64 = PCD | PWT;
const PAT_VALUE: u64 = 0x0007_0106_0007_0106;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    WriteBack,
    WriteCombining,
    Uncached,
}

impl Cache {
    fn bits(self) -> u64 {
        match self {
            Cache::WriteBack => 0,
            Cache::WriteCombining => CACHE_WC,
            Cache::Uncached => CACHE_UC,
        }
    }
}

/// Switches this CPU to the kernel-only address space.
pub fn activate_kernel_space() {
    if let Some(k) = KERNEL_SPACE.lock().as_ref() {
        k.activate();
    }
}

pub fn init_pat() {
    unsafe { x86::wrmsr(x86::msr::IA32_PAT, PAT_VALUE) };
}

fn table(phys: u64) -> &'static mut [u64; 512] {
    unsafe { &mut *(phys_to_virt(phys) as *mut [u64; 512]) }
}

fn new_table() -> u64 {
    let page = alloc_frame().expect("out of memory for page tables");
    table(page).fill(0);
    page
}

fn idx(v: u64, level: u32) -> usize {
    ((v >> (12 + 9 * level)) & 0x1ff) as usize
}

#[derive(Debug)]
pub struct AddressSpace {
    pub pml4: u64,
}

/// The kernel's template address space; every process copies its upper half.
pub static KERNEL_SPACE: SpinLock<Option<AddressSpace>> = SpinLock::new(None);

impl AddressSpace {
    /// Walks to the table at `level` (2 = PDPT, 1 = PD, 0 = PT) for `virt`,
    /// creating intermediate tables. Fails if a huge page is in the way.
    fn walk_create(&mut self, virt: u64, level: u32, user: bool) -> Option<u64> {
        let mut t = self.pml4;
        for l in (level + 1..=3).rev() {
            let e = &mut table(t)[idx(virt, l)];
            if *e & PRESENT == 0 {
                *e = new_table() | PRESENT | WRITABLE | if user { USER } else { 0 };
            } else if *e & HUGE != 0 {
                return None;
            } else if user {
                *e |= USER;
            }
            t = *e & ADDR_MASK;
        }
        Some(t)
    }

    /// Maps a single page of the given size (12, 21 or 30 bits).
    fn map_one(&mut self, virt: u64, phys: u64, size_bits: u32, flags: u64) -> bool {
        let level = (size_bits - 12) / 9;
        let user = flags & USER != 0;
        let Some(t) = self.walk_create(virt, level, user) else { return false };
        let huge = if level > 0 { HUGE } else { 0 };
        table(t)[idx(virt, level)] = (phys & ADDR_MASK) | flags | huge | PRESENT;
        true
    }

    /// Maps `[virt, virt + len)` to `[phys, ..)`, using 1 GiB and 2 MiB pages
    /// where alignment allows.
    pub fn map_range(&mut self, virt: u64, phys: u64, len: u64, flags: u64, allow_huge: bool) {
        let mut off = 0;
        while off < len {
            let (v, p, left) = (virt + off, phys + off, len - off);
            let size = if allow_huge && v % SIZE_1G == 0 && p % SIZE_1G == 0 && left >= SIZE_1G {
                30
            } else if allow_huge && v % SIZE_2M == 0 && p % SIZE_2M == 0 && left >= SIZE_2M {
                21
            } else {
                12
            };
            if !self.map_one(v, p, size, flags) {
                // A huge page already covers this address; skip to its end.
                off += PAGE_SIZE;
                continue;
            }
            off += 1 << size;
        }
    }

    /// Maps one 4 KiB page with explicit flags and cache mode.
    pub fn map_page(&mut self, virt: u64, phys: u64, flags: u64, cache: Cache) {
        self.map_one(virt, phys, 12, flags | cache.bits());
        unsafe { x86::invlpg(virt) };
    }

    /// The leaf entry (with flags) mapping `virt`, if any.
    pub fn leaf_entry(&self, virt: u64) -> Option<u64> {
        let mut t = self.pml4;
        for level in (0..=3).rev() {
            let e = table(t)[idx(virt, level)];
            if e & PRESENT == 0 {
                return None;
            }
            if level == 0 || e & HUGE != 0 {
                return Some(e);
            }
            t = e & ADDR_MASK;
        }
        None
    }

    /// Translates a virtual address (any page size).
    pub fn translate(&self, virt: u64) -> Option<u64> {
        let mut t = self.pml4;
        for level in (0..=3).rev() {
            let e = table(t)[idx(virt, level)];
            if e & PRESENT == 0 {
                return None;
            }
            if level == 0 || e & HUGE != 0 {
                let mask = (1u64 << (12 + 9 * level)) - 1;
                return Some((e & ADDR_MASK & !mask) | (virt & mask));
            }
            t = e & ADDR_MASK;
        }
        None
    }

    /// Removes a 4 KiB mapping; returns the physical page it pointed to.
    pub fn unmap(&mut self, virt: u64) -> Option<u64> {
        let mut t = self.pml4;
        for level in (1..=3).rev() {
            let e = table(t)[idx(virt, level)];
            if e & PRESENT == 0 || e & HUGE != 0 {
                return None;
            }
            t = e & ADDR_MASK;
        }
        let e = &mut table(t)[idx(virt, 0)];
        if *e & PRESENT == 0 {
            return None;
        }
        let phys = *e & ADDR_MASK;
        *e = 0;
        unsafe { x86::invlpg(virt) };
        Some(phys)
    }

    /// A new process address space sharing the kernel half.
    pub fn new_user() -> AddressSpace {
        let pml4 = new_table();
        let kernel = KERNEL_SPACE.lock();
        let k = kernel.as_ref().expect("kernel address space not initialised");
        table(pml4)[256..].copy_from_slice(&table(k.pml4)[256..]);
        AddressSpace { pml4 }
    }

    pub fn activate(&self) {
        if x86::read_cr3() & ADDR_MASK != self.pml4 {
            unsafe { x86::write_cr3(self.pml4) };
        }
    }

    /// Frees the page-table pages of the user half (not the mapped frames).
    pub fn free_user_tables(&mut self) {
        fn free_level(t: u64, level: u32) {
            for &e in table(t).iter() {
                if e & PRESENT != 0 && e & HUGE == 0 && level > 0 {
                    free_level(e & ADDR_MASK, level - 1);
                }
            }
            super::free_frame(t);
        }
        for i in 0..256 {
            let e = table(self.pml4)[i];
            if e & PRESENT != 0 {
                free_level(e & ADDR_MASK, 2);
            }
        }
        super::free_frame(self.pml4);
    }
}

unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_end: u8;
    static __kernel_end: u8;
}

/// Builds Keel's own kernel address space and switches to it.
pub fn init_kernel_space(info: &BootInfo) {
    init_pat();
    let mut space = AddressSpace { pml4: new_table() };

    // Pre-create every kernel-half PDPT so the upper half never changes at
    // the top level and can be shared by copying PML4 slots once.
    for slot in 256..512 {
        table(space.pml4)[slot] = new_table() | PRESENT | WRITABLE;
    }

    // Direct map of RAM-like regions (no execute).
    let ram = |k: u32| {
        matches!(
            k,
            region::USABLE
                | region::LOADER_RECLAIMABLE
                | region::BOOT_DATA
                | region::BOOT_PAGE_TABLES
                | region::KERNEL_IMAGE
                | region::ACPI_RECLAIMABLE
                | region::ACPI_NVS
        )
    };
    for r in info.regions().iter().filter(|r| ram(r.kind)) {
        space.map_range(DIRECT_MAP_BASE + r.base, r.base, r.pages * PAGE_SIZE, WRITABLE | NO_EXECUTE | GLOBAL, true);
    }

    // Kernel image, W^X by section.
    let virt = |s: &u8| s as *const u8 as u64;
    let (start, text_end, rodata_end, end) = unsafe {
        (virt(&__kernel_start), virt(&__text_end), virt(&__rodata_end), virt(&__kernel_end))
    };
    let phys_of = |v: u64| info.kernel_phys + (v - info.kernel_virt);
    space.map_range(start, phys_of(start), text_end - start, GLOBAL, false);
    space.map_range(text_end, phys_of(text_end), rodata_end - text_end, NO_EXECUTE | GLOBAL, false);
    space.map_range(rodata_end, phys_of(rodata_end), end - rodata_end, WRITABLE | NO_EXECUTE | GLOBAL, false);
    // Anything the linker placed past __kernel_end (defensive): data, no exec.
    let image_end = info.kernel_virt + info.kernel_size;
    if image_end > end {
        space.map_range(end, phys_of(end), image_end - end, WRITABLE | NO_EXECUTE | GLOBAL, false);
    }

    // Enforce read-only pages in ring 0 and enable global pages.
    unsafe {
        x86::write_cr0(x86::read_cr0() | x86::cr0::WP);
        x86::write_cr4(x86::read_cr4() | x86::cr4::PGE);
        x86::write_cr3(space.pml4);
    }
    *KERNEL_SPACE.lock() = Some(space);
}

/// Maps device memory into the direct-map window and returns its address.
pub fn map_mmio(phys: u64, len: u64, cache: Cache) -> u64 {
    let base = phys & !(PAGE_SIZE - 1);
    let end = (phys + len).div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let mut guard = KERNEL_SPACE.lock();
    let space = guard.as_mut().expect("kernel address space not initialised");
    for p in (base..end).step_by(PAGE_SIZE as usize) {
        let v = DIRECT_MAP_BASE + p;
        if space.translate(v).is_none() {
            space.map_one(v, p, 12, WRITABLE | NO_EXECUTE | GLOBAL | cache.bits());
        }
    }
    DIRECT_MAP_BASE + phys
}
