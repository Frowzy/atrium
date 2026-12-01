//! Application-processor bring-up: a real-mode trampoline at 0x8000 walks
//! each AP from 16-bit real mode to 64-bit long mode and into Keel.

use crate::arch::{apic, gdt::CpuTables, idt};
use crate::mem::paging::{AddressSpace, KERNEL_SPACE, WRITABLE};
use crate::mem::phys_to_virt;
use crate::{cpu, kprintln, sched, time};
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, Ordering};

const TRAMPOLINE: u64 = 0x8000;

global_asm!(
    r#"
.section .rodata
.global keel_ap_trampoline_start
.global keel_ap_trampoline_end
.global keel_ap_slot_pml4
.global keel_ap_slot_stack
.global keel_ap_slot_entry
.global keel_ap_slot_arg
.code16
keel_ap_trampoline_start:
    cli
    cld
    xorw %ax, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    lgdtl (ap_gdt_ptr - keel_ap_trampoline_start + 0x8000)
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $0x08, $(ap_prot32 - keel_ap_trampoline_start + 0x8000)
.code32
ap_prot32:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl %cr4, %eax
    orl $0x20, %eax
    movl %eax, %cr4
    movl (keel_ap_slot_pml4 - keel_ap_trampoline_start + 0x8000), %eax
    movl %eax, %cr3
    movl $0xC0000080, %ecx
    rdmsr
    orl $0x900, %eax
    wrmsr
    movl %cr0, %eax
    orl $0x80010000, %eax
    movl %eax, %cr0
    ljmpl $0x18, $(ap_long64 - keel_ap_trampoline_start + 0x8000)
.code64
ap_long64:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movq (keel_ap_slot_stack - keel_ap_trampoline_start + 0x8000), %rsp
    movq (keel_ap_slot_arg - keel_ap_trampoline_start + 0x8000), %rdi
    movq (keel_ap_slot_entry - keel_ap_trampoline_start + 0x8000), %rax
    xorl %ebp, %ebp
    pushq %rbp
    jmpq *%rax
.balign 8
ap_gdt:
    .quad 0
    .quad 0x00CF9A000000FFFF
    .quad 0x00CF92000000FFFF
    .quad 0x00AF9A000000FFFF
ap_gdt_ptr:
    .word ap_gdt_ptr - ap_gdt - 1
    .long ap_gdt - keel_ap_trampoline_start + 0x8000
.balign 8
keel_ap_slot_pml4: .quad 0
keel_ap_slot_stack: .quad 0
keel_ap_slot_entry: .quad 0
keel_ap_slot_arg: .quad 0
keel_ap_trampoline_end:
.code64
.section .text
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static keel_ap_trampoline_start: u8;
    static keel_ap_trampoline_end: u8;
    static keel_ap_slot_pml4: u8;
    static keel_ap_slot_stack: u8;
    static keel_ap_slot_entry: u8;
    static keel_ap_slot_arg: u8;
}

static AP_STARTED: AtomicBool = AtomicBool::new(false);

fn offset_of(sym: &u8) -> u64 {
    sym as *const u8 as u64 - unsafe { &keel_ap_trampoline_start as *const u8 as u64 }
}

fn write_slot(sym: &u8, value: u64) {
    let addr = phys_to_virt(TRAMPOLINE + offset_of(sym)) as *mut u64;
    unsafe { addr.write_volatile(value) };
}

fn spin_us(us: u64) {
    let end = time::now_us() + us;
    while time::now_us() < end {
        x86::pause();
    }
}

/// Starts every enabled AP listed in the MADT. Returns how many came up.
pub fn start_aps(acpi: &crate::acpi::Acpi) -> usize {
    let bsp = apic::id();
    let targets: alloc::vec::Vec<u32> =
        acpi.cpus.iter().filter(|c| c.enabled && c.apic_id != bsp).map(|c| c.apic_id).collect();
    if targets.is_empty() {
        return 0;
    }

    // Copy the trampoline to 0x8000.
    let start = unsafe { &keel_ap_trampoline_start as *const u8 };
    let len = unsafe { &keel_ap_trampoline_end as *const u8 as usize - start as usize };
    unsafe { core::ptr::copy_nonoverlapping(start, phys_to_virt(TRAMPOLINE) as *mut u8, len) };

    // Temporary page tables: the kernel half plus an identity map of the low
    // 2 MiB, so the trampoline survives turning paging on. Must sit < 4 GiB.
    let mut boot_space = AddressSpace::new_user();
    boot_space.map_range(0, 0, 2 << 20, WRITABLE, true);
    assert!(boot_space.pml4 < (1 << 32), "AP page tables above 4 GiB");

    let mut started = 0;
    for (i, apic_id) in targets.into_iter().enumerate() {
        let index = i + 1;
        let stack = alloc::vec![0u8; sched::KERNEL_STACK_SIZE].leak();
        let top = (stack.as_ptr() as u64 + stack.len() as u64) & !0xF;
        unsafe {
            write_slot(&keel_ap_slot_pml4, boot_space.pml4);
            write_slot(&keel_ap_slot_stack, top);
            write_slot(&keel_ap_slot_entry, keel_ap_entry as *const () as u64);
            write_slot(&keel_ap_slot_arg, ((apic_id as u64) << 32) | index as u64);
        }
        AP_STARTED.store(false, Ordering::SeqCst);
        apic::send_init(apic_id);
        spin_us(10_000);
        for _ in 0..2 {
            apic::send_startup(apic_id, (TRAMPOLINE >> 12) as u8);
            let deadline = time::now_us() + 200_000;
            while !AP_STARTED.load(Ordering::SeqCst) && time::now_us() < deadline {
                x86::pause();
            }
            if AP_STARTED.load(Ordering::SeqCst) {
                break;
            }
        }
        if AP_STARTED.load(Ordering::SeqCst) {
            started += 1;
        } else {
            kprintln!("CPU with APIC id {apic_id} did not start");
        }
    }
    boot_space.free_user_tables();
    started
}

extern "sysv64" fn keel_ap_entry(arg: u64) -> ! {
    let index = (arg & 0xFFFF_FFFF) as usize;
    let apic_id = (arg >> 32) as u32;
    // Leave the trampoline tables for the real kernel space.
    KERNEL_SPACE.lock().as_ref().expect("kernel space").activate();
    unsafe {
        x86::write_cr4(x86::read_cr4() | x86::cr4::PGE);
    }
    crate::mem::paging::init_pat();
    let tables = CpuTables::new();
    let tables_ptr: *mut CpuTables = tables;
    unsafe { (*tables_ptr).load() };
    idt::load();
    let this = cpu::install(index, apic_id, unsafe { &mut *tables_ptr });
    cpu::enable_sse();
    cpu::enable_protections();
    crate::syscall::init_cpu();
    apic::enable(0);
    sched::adopt_boot_context(this, "idle");
    AP_STARTED.store(true, Ordering::SeqCst);
    apic::start_timer(sched::TICK_MS);
    sched::idle_loop()
}
