//! Per-CPU GDT and TSS.
//!
//! Selector layout is fixed by SYSCALL/SYSRET: user data must sit directly
//! below user code (STAR[63:48] + 8 / + 16).

use alloc::boxed::Box;
use core::arch::asm;
use core::mem::size_of;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const USER_DS: u16 = 0x18 | 3;
pub const USER_CS: u16 = 0x20 | 3;
pub const TSS_SELECTOR: u16 = 0x28;

const KERNEL_CODE: u64 = 0x00AF_9A00_0000_FFFF;
const KERNEL_DATA: u64 = 0x00CF_9200_0000_FFFF;
const USER_DATA: u64 = 0x00CF_F200_0000_FFFF;
const USER_CODE: u64 = 0x00AF_FA00_0000_FFFF;

/// Interrupt stack table slots (1-based, as encoded in IDT gates).
pub const IST_DOUBLE_FAULT: u8 = 1;
pub const IST_NMI: u8 = 2;
pub const IST_MACHINE_CHECK: u8 = 3;

const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, packed(4))]
pub struct Tss {
    _reserved0: u32,
    pub rsp: [u64; 3],
    _reserved1: u64,
    pub ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    pub iomap_base: u16,
}

#[repr(C, align(16))]
pub struct CpuTables {
    gdt: [u64; 7],
    tss: Tss,
}

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

impl CpuTables {
    /// Allocates GDT + TSS (+ IST stacks) for one CPU. They live forever.
    pub fn new() -> &'static mut CpuTables {
        let tables = Box::leak(Box::new(CpuTables {
            gdt: [0, KERNEL_CODE, KERNEL_DATA, USER_DATA, USER_CODE, 0, 0],
            tss: Tss {
                _reserved0: 0,
                rsp: [0; 3],
                _reserved1: 0,
                ist: [0; 7],
                _reserved2: 0,
                _reserved3: 0,
                iomap_base: size_of::<Tss>() as u16,
            },
        }));
        let mut ist = [0u64; 7];
        for slot in ist.iter_mut().take(3) {
            let stack = Box::leak(alloc::vec![0u8; IST_STACK_SIZE].into_boxed_slice());
            *slot = (stack.as_ptr() as u64 + IST_STACK_SIZE as u64) & !0xF;
        }
        tables.tss.ist = ist;

        let base = &tables.tss as *const Tss as u64;
        let limit = (size_of::<Tss>() - 1) as u64;
        tables.gdt[5] = (limit & 0xFFFF)
            | (base & 0xFF_FFFF) << 16
            | 0x89 << 40 // present, type 9: available 64-bit TSS
            | ((limit >> 16) & 0xF) << 48
            | ((base >> 24) & 0xFF) << 56;
        tables.gdt[6] = base >> 32;
        tables
    }

    /// Sets the stack the CPU switches to on entry from ring 3.
    pub fn set_kernel_stack(&mut self, top: u64) {
        let mut rsp = self.tss.rsp;
        rsp[0] = top;
        self.tss.rsp = rsp;
    }

    /// Loads this GDT and TSS on the current CPU.
    pub fn load(&'static self) {
        let ptr = DescriptorPointer { limit: (size_of::<[u64; 7]>() - 1) as u16, base: self.gdt.as_ptr() as u64 };
        unsafe {
            asm!(
                "lgdt [{ptr}]",
                "push {cs}",
                "lea {tmp}, [rip + 55f]",
                "push {tmp}",
                "retfq",
                "55:",
                "mov ds, {ds:x}",
                "mov es, {ds:x}",
                "mov ss, {ds:x}",
                "xor {tmp:e}, {tmp:e}",
                "mov fs, {tmp:x}",
                "mov gs, {tmp:x}",
                "ltr {tss:x}",
                ptr = in(reg) &ptr,
                cs = in(reg) KERNEL_CS as u64,
                ds = in(reg) KERNEL_DS as u64,
                tss = in(reg) TSS_SELECTOR as u64,
                tmp = out(reg) _,
            );
        }
    }
}
