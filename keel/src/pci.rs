//! PCI Express enumeration over ECAM (from the PCI Local Bus and PCIe base
//! specifications). Devices are handed to user-space drivers as capabilities;
//! the kernel keeps BAR sizing, bus mastering and MSI-X programming.

use crate::acpi::Acpi;
use crate::mem::paging::{Cache, map_mmio};
use crate::object::{Error, Interrupt};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, Default)]
pub struct Bar {
    pub phys: u64,
    pub size: u64,
    pub io: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Msix {
    pub cap: u16,
    pub table_size: u16,
    pub table_bar: u8,
    pub table_offset: u32,
}

pub struct PciDevice {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    cfg: u64,
    pub bars: [Bar; 6],
    pub msix: Option<Msix>,
    pub claimed: AtomicBool,
}

impl PciDevice {
    pub fn read32(&self, off: u16) -> u32 {
        unsafe { ((self.cfg + (off as u64 & 0xFFC)) as *const u32).read_volatile() }
    }
    pub fn write32(&self, off: u16, v: u32) {
        unsafe { ((self.cfg + (off as u64 & 0xFFC)) as *mut u32).write_volatile(v) }
    }
    pub fn read16(&self, off: u16) -> u16 {
        (self.read32(off & !3) >> ((off & 2) * 8)) as u16
    }
    pub fn read8(&self, off: u16) -> u8 {
        (self.read32(off & !3) >> ((off & 3) * 8)) as u8
    }
    pub fn write16(&self, off: u16, v: u16) {
        let shift = (off & 2) * 8;
        let old = self.read32(off & !3);
        self.write32(off & !3, (old & !(0xFFFF << shift)) | (v as u32) << shift);
    }

    /// Memory decoding + bus mastering on, legacy INTx off.
    pub fn enable(&self) {
        let cmd = self.read16(0x04);
        self.write16(0x04, cmd | (1 << 1) | (1 << 2) | (1 << 10));
    }

    /// Routes MSI-X table entry `index` to `irq` on the boot CPU.
    pub fn route_msix(&self, index: u16, irq: &Interrupt, apic_id: u32) -> Result<(), Error> {
        let m = self.msix.ok_or(Error::NotSupported)?;
        if index >= m.table_size {
            return Err(Error::InvalidArgs);
        }
        let bar = self.bars.get(m.table_bar as usize).ok_or(Error::NotSupported)?;
        if bar.phys == 0 || bar.io {
            return Err(Error::NotSupported);
        }
        let table = map_mmio(bar.phys + m.table_offset as u64, m.table_size as u64 * 16, Cache::Uncached);
        let entry = (table + index as u64 * 16) as *mut u32;
        unsafe {
            entry.write_volatile(0xFEE0_0000 | (apic_id & 0xFF) << 12);
            entry.add(1).write_volatile(0);
            entry.add(2).write_volatile(irq.vector as u32);
            entry.add(3).write_volatile(0); // unmasked
        }
        let ctrl = self.read16(m.cap + 2);
        self.write16(m.cap + 2, (ctrl | (1 << 15)) & !(1 << 14));
        Ok(())
    }

    pub fn claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::SeqCst)
    }
}

pub fn enumerate(acpi: &Acpi) -> Vec<Arc<PciDevice>> {
    let mut found = Vec::new();
    for ecam in &acpi.ecam {
        if ecam.segment != 0 {
            continue;
        }
        for bus in ecam.start_bus..=ecam.end_bus {
            for dev in 0..32u8 {
                for func in 0..8u8 {
                    let phys = ecam.base
                        + (((bus - ecam.start_bus) as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12);
                    let cfg = map_mmio(phys, 4096, Cache::Uncached);
                    let id = unsafe { (cfg as *const u32).read_volatile() };
                    if id & 0xFFFF == 0xFFFF {
                        if func == 0 {
                            break;
                        }
                        continue;
                    }
                    let header = unsafe { ((cfg + 0x0C) as *const u32).read_volatile() } >> 16 & 0xFF;
                    if let Some(d) = probe(cfg, bus, dev, func, id, header as u8) {
                        found.push(Arc::new(d));
                    }
                    if func == 0 && header & 0x80 == 0 {
                        break; // single-function device
                    }
                }
            }
        }
    }
    found
}

fn probe(cfg: u64, bus: u8, dev: u8, func: u8, id: u32, header: u8) -> Option<PciDevice> {
    let mut d = PciDevice {
        bus,
        dev,
        func,
        vendor: id as u16,
        device: (id >> 16) as u16,
        class: 0,
        subclass: 0,
        prog_if: 0,
        cfg,
        bars: [Bar::default(); 6],
        msix: None,
        claimed: AtomicBool::new(false),
    };
    let class = d.read32(0x08);
    d.class = (class >> 24) as u8;
    d.subclass = (class >> 16) as u8;
    d.prog_if = (class >> 8) as u8;
    if header & 0x7F != 0 {
        return Some(d); // bridges: no BARs to hand out
    }

    // Size the BARs with memory decoding off.
    let cmd = d.read16(0x04);
    d.write16(0x04, cmd & !0x3);
    let mut i = 0;
    while i < 6 {
        let off = 0x10 + 4 * i as u16;
        let orig = d.read32(off);
        if orig & 1 == 1 {
            d.write32(off, u32::MAX);
            let mask = d.read32(off) & !0x3;
            d.write32(off, orig);
            d.bars[i] = Bar { phys: (orig & !0x3) as u64, size: (!mask).wrapping_add(1) as u64 & 0xFFFF, io: true };
            i += 1;
            continue;
        }
        let is64 = (orig >> 1) & 3 == 2;
        d.write32(off, u32::MAX);
        let lo_mask = d.read32(off) & !0xF;
        d.write32(off, orig);
        let (mut phys, mut mask) = ((orig & !0xF) as u64, lo_mask as u64 | 0xFFFF_FFFF_0000_0000);
        if is64 {
            let orig_hi = d.read32(off + 4);
            d.write32(off + 4, u32::MAX);
            let hi_mask = d.read32(off + 4);
            d.write32(off + 4, orig_hi);
            phys |= (orig_hi as u64) << 32;
            mask = (hi_mask as u64) << 32 | lo_mask as u64;
        }
        let size = if lo_mask == 0 && (!is64 || mask >> 32 == 0) { 0 } else { (!mask).wrapping_add(1) };
        d.bars[i] = Bar { phys, size, io: false };
        i += if is64 { 2 } else { 1 };
    }
    d.write16(0x04, cmd);

    // Capabilities: MSI-X.
    if d.read16(0x06) & (1 << 4) != 0 {
        let mut ptr = d.read8(0x34) & !3;
        let mut guard = 0;
        while ptr != 0 && guard < 48 {
            let cap_id = d.read8(ptr as u16);
            if cap_id == 0x11 {
                let ctrl = d.read16(ptr as u16 + 2);
                let table = d.read32(ptr as u16 + 4);
                d.msix = Some(Msix {
                    cap: ptr as u16,
                    table_size: (ctrl & 0x7FF) + 1,
                    table_bar: (table & 7) as u8,
                    table_offset: table & !7,
                });
            }
            ptr = d.read8(ptr as u16 + 1) & !3;
            guard += 1;
        }
    }
    Some(d)
}

pub fn describe(d: &PciDevice) -> &'static str {
    match (d.vendor, d.device) {
        (0x1AF4, 0x1041) => "virtio-net",
        (0x1AF4, 0x1042) => "virtio-blk",
        (0x1AF4, 0x1052) => "virtio-input",
        (0x1AF4, 0x1050) => "virtio-gpu",
        (0x1AF4, _) => "virtio",
        (0x8086, 0x29C0) => "q35 host bridge",
        (0x8086, 0x2918) => "ICH9 LPC",
        (0x8086, 0x2922) => "ICH9 AHCI",
        (0x8086, 0x2930) => "ICH9 SMBus",
        (0x1234, 0x1111) => "VGA",
        (0x8086, 0x10C9) => "Intel 82576 Ethernet",
        (0x8086, 0x15F2 | 0x15F3) => "Intel I225 Ethernet",
        _ if (d.class, d.subclass) == (0x01, 0x08) => "NVMe",
        _ if (d.class, d.subclass, d.prog_if) == (0x0C, 0x03, 0x30) => "xHCI (USB)",
        _ => "device",
    }
}
