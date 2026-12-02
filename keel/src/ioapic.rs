//! The I/O APIC (Intel 82093AA datasheet; ACPI MADT): routes legacy
//! interrupts, such as the PS/2 keyboard's IRQ 1, to a vector. PCI devices
//! use MSI-X instead and never come through here.

use crate::acpi::Acpi;
use crate::mem::paging::{Cache, map_mmio};

fn read(base: u64, reg: u32) -> u32 {
    unsafe {
        (base as *mut u32).write_volatile(reg);
        ((base + 0x10) as *const u32).read_volatile()
    }
}

fn write(base: u64, reg: u32, v: u32) {
    unsafe {
        (base as *mut u32).write_volatile(reg);
        ((base + 0x10) as *mut u32).write_volatile(v);
    }
}

/// Routes ISA `irq` (through any MADT override) to `vector` on the CPU
/// with `apic_id`; returns the GSI used.
pub fn route_isa(acpi: &Acpi, irq: u8, vector: u8, apic_id: u32) -> Result<u32, &'static str> {
    let (gsi, flags) = acpi.overrides.iter().find(|(src, _, _)| *src == irq).map(|(_, g, f)| (*g, *f)).unwrap_or((irq as u32, 0));
    for io in &acpi.ioapics {
        let base = map_mmio(io.address, 0x20, Cache::Uncached);
        let entries = (read(base, 1) >> 16 & 0xFF) + 1;
        if !(io.gsi_base..io.gsi_base + entries).contains(&gsi) {
            continue;
        }
        let idx = gsi - io.gsi_base;
        // MPS INTI flags: polarity in bits 0-1 (3 = active low), trigger in
        // bits 2-3 (3 = level); ISA defaults are active high, edge.
        let low_active = flags & 3 == 3;
        let level = (flags >> 2) & 3 == 3;
        let lo = vector as u32 | (low_active as u32) << 13 | (level as u32) << 15;
        write(base, 0x10 + 2 * idx + 1, apic_id << 24);
        write(base, 0x10 + 2 * idx, lo);
        return Ok(gsi);
    }
    Err("no I/O APIC serves that interrupt")
}
