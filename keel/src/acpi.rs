//! ACPI static tables (from the ACPI 6.5 specification): RSDP, XSDT/RSDT,
//! MADT (CPUs, I/O APICs), MCFG (PCIe ECAM) and FADT (PM timer, century).
//! Every table's checksum is verified before it is trusted.

use crate::mem::phys_to_virt;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug)]
pub struct Cpu {
    pub apic_id: u32,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct IoApic {
    pub id: u8,
    pub address: u64,
    pub gsi_base: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Ecam {
    pub base: u64,
    pub segment: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

#[derive(Debug, Default)]
pub struct Acpi {
    pub revision: u8,
    pub oem: [u8; 6],
    pub lapic_address: u64,
    pub cpus: Vec<Cpu>,
    pub ioapics: Vec<IoApic>,
    pub ecam: Vec<Ecam>,
    pub pm_timer_port: Option<u16>,
    pub century_register: u8,
    pub tables: Vec<[u8; 4]>,
}

impl Acpi {
    pub fn enabled_cpus(&self) -> usize {
        self.cpus.iter().filter(|c| c.enabled).count()
    }
    pub fn oem(&self) -> &str {
        core::str::from_utf8(&self.oem).unwrap_or("?").trim_end()
    }
}

fn bytes(phys: u64, len: usize) -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(phys_to_virt(phys) as *const u8, len) }
}

fn checksum_ok(data: &[u8]) -> bool {
    data.iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0
}

fn u16_at(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

/// Returns the bytes of a system description table if its checksum is valid.
fn table(phys: u64) -> Option<&'static [u8]> {
    if phys == 0 {
        return None;
    }
    let header = bytes(phys, 36);
    let len = u32_at(header, 4) as usize;
    if !(36..=16 << 20).contains(&len) {
        return None;
    }
    let data = bytes(phys, len);
    checksum_ok(data).then_some(data)
}

pub fn parse(rsdp_phys: u64) -> Result<Acpi, &'static str> {
    if rsdp_phys == 0 {
        return Err("no RSDP from firmware");
    }
    let rsdp = bytes(rsdp_phys, 20);
    if &rsdp[0..8] != b"RSD PTR " || !checksum_ok(rsdp) {
        return Err("bad RSDP");
    }
    let mut acpi = Acpi { revision: rsdp[15], ..Default::default() };
    acpi.oem.copy_from_slice(&rsdp[9..15]);

    // Collect table addresses from the XSDT (ACPI 2.0+) or the RSDT.
    let mut addrs = Vec::new();
    if acpi.revision >= 2 {
        let rsdp_full = bytes(rsdp_phys, 36);
        if !checksum_ok(rsdp_full) {
            return Err("bad extended RSDP checksum");
        }
        let xsdt = table(u64_at(rsdp_full, 24)).ok_or("bad XSDT")?;
        for i in 0..(xsdt.len() - 36) / 8 {
            addrs.push(u64_at(xsdt, 36 + i * 8));
        }
    } else {
        let rsdt = table(u32_at(rsdp, 16) as u64).ok_or("bad RSDT")?;
        for i in 0..(rsdt.len() - 36) / 4 {
            addrs.push(u32_at(rsdt, 36 + i * 4) as u64);
        }
    }

    for addr in addrs {
        let Some(t) = table(addr) else { continue };
        let sig: [u8; 4] = t[0..4].try_into().unwrap();
        acpi.tables.push(sig);
        match &sig {
            b"APIC" => parse_madt(t, &mut acpi),
            b"MCFG" => parse_mcfg(t, &mut acpi),
            b"FACP" => parse_fadt(t, &mut acpi),
            _ => {}
        }
    }
    if acpi.cpus.is_empty() {
        return Err("MADT lists no processors");
    }
    Ok(acpi)
}

fn parse_madt(t: &[u8], acpi: &mut Acpi) {
    acpi.lapic_address = u32_at(t, 36) as u64;
    let mut off = 44;
    while off + 2 <= t.len() {
        let (kind, len) = (t[off], t[off + 1] as usize);
        if len < 2 || off + len > t.len() {
            break;
        }
        let e = &t[off..off + len];
        match kind {
            0 if len >= 8 => {
                let flags = u32_at(e, 4);
                acpi.cpus.push(Cpu { apic_id: e[3] as u32, enabled: flags & 1 != 0 });
            }
            1 if len >= 12 => {
                acpi.ioapics.push(IoApic { id: e[2], address: u32_at(e, 4) as u64, gsi_base: u32_at(e, 8) })
            }
            5 if len >= 12 => acpi.lapic_address = u64_at(e, 4),
            9 if len >= 16 => {
                let id = u32_at(e, 4);
                let flags = u32_at(e, 8);
                if !acpi.cpus.iter().any(|c| c.apic_id == id) {
                    acpi.cpus.push(Cpu { apic_id: id, enabled: flags & 1 != 0 });
                }
            }
            _ => {}
        }
        off += len;
    }
}

fn parse_mcfg(t: &[u8], acpi: &mut Acpi) {
    let mut off = 44;
    while off + 16 <= t.len() {
        acpi.ecam.push(Ecam {
            base: u64_at(t, off),
            segment: u16_at(t, off + 8),
            start_bus: t[off + 10],
            end_bus: t[off + 11],
        });
        off += 16;
    }
}

fn parse_fadt(t: &[u8], acpi: &mut Acpi) {
    if t.len() >= 80 {
        let port = u32_at(t, 76);
        if port != 0 && port <= 0xFFFF {
            acpi.pm_timer_port = Some(port as u16);
        }
    }
    if t.len() > 108 {
        acpi.century_register = t[108];
    }
}
