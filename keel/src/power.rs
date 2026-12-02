//! ACPI power events: the power button, the lid, and switching off.
//!
//! A kernel thread loads the DSDT and SSDTs into lib/aml, turns on ACPI
//! mode, and every 50 ms looks at the fixed power-button status, the
//! general-purpose events (running their _Lxx/_Exx methods, or the embedded
//! controller's _Qxx queries), and Notify()s from the firmware's code. It
//! tells the broker over a channel, and switches off (S5) or restarts when
//! the broker asks on that same channel: holding the channel is the
//! permission. Polling instead of the SCI interrupt costs nothing visible
//! at 20 Hz; the interrupt can replace it later.

use crate::acpi::{Acpi, Ecam, Fadt};
use crate::kprintln;
use crate::mem::paging::{Cache, map_mmio};
use crate::object::{ChannelEnd, Message, channel_pair};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use aml::{Aml, Host, Value};
use proto::{Reader, Writer, power as msg};

const PWRBTN_STS: u16 = 1 << 8;
const SLP_EN: u16 = 1 << 13;
const SCI_EN: u16 = 1 << 0;
const POLL_US: u64 = 50_000;

/// Port I/O, memory, PCI configuration space and the embedded controller,
/// for the AML interpreter.
struct KernelHost {
    ecam: Vec<Ecam>,
    /// The EC's (data, command/status) ports, once found.
    ec: Option<(u16, u16)>,
    pages: BTreeMap<u64, u64>,
}

/// Sleeps this kernel thread. The scheduler must be entered with
/// interrupts off (as from a syscall); they come back on afterwards.
fn nap(us: u64) {
    unsafe { x86::cli() };
    crate::sched::sleep_until(crate::time::now_us() + us);
    unsafe { x86::sti() };
}

fn inb(p: u16) -> u8 {
    unsafe { x86::inb(p) }
}
fn outb(p: u16, v: u8) {
    unsafe { x86::outb(p, v) }
}
fn inw(p: u16) -> u16 {
    unsafe { x86::inw(p) }
}
fn outw(p: u16, v: u16) {
    unsafe { x86::outw(p, v) }
}

impl KernelHost {
    fn virt(&mut self, phys: u64) -> u64 {
        let page = phys & !0xFFF;
        let v = *self.pages.entry(page).or_insert_with(|| map_mmio(page, 0x1000, Cache::Uncached));
        v + (phys & 0xFFF)
    }

    fn pci_addr(&mut self, seg: u16, bus: u8, dev: u8, func: u8, off: u16) -> Option<u64> {
        let e = self.ecam.iter().find(|e| e.segment == seg && (e.start_bus..=e.end_bus).contains(&bus))?;
        let phys = e.base + (((bus - e.start_bus) as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12 | off as u64);
        Some(self.virt(phys))
    }

    /// Waits for the EC's status bits (bit 0: output full, bit 1: input full).
    fn ec_wait(&self, cmd: u16, want_obf: bool) -> bool {
        for _ in 0..100_000 {
            let s = inb(cmd);
            if want_obf && s & 1 != 0 || !want_obf && s & 2 == 0 {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// QR_EC: which _Qxx method the EC wants run (0: none).
    fn ec_query(&mut self) -> u8 {
        let Some((data, cmd)) = self.ec else { return 0 };
        if !self.ec_wait(cmd, false) {
            return 0;
        }
        outb(cmd, 0x84);
        if !self.ec_wait(cmd, true) {
            return 0;
        }
        inb(data)
    }
}

fn read_width(v: *const u8, w: u8) -> u64 {
    unsafe {
        match w {
            1 => (v as *const u8).read_volatile() as u64,
            2 => (v as *const u16).read_volatile() as u64,
            4 => (v as *const u32).read_volatile() as u64,
            _ => (v as *const u64).read_volatile(),
        }
    }
}

fn write_width(v: *mut u8, w: u8, x: u64) {
    unsafe {
        match w {
            1 => (v as *mut u8).write_volatile(x as u8),
            2 => (v as *mut u16).write_volatile(x as u16),
            4 => (v as *mut u32).write_volatile(x as u32),
            _ => (v as *mut u64).write_volatile(x),
        }
    }
}

impl Host for KernelHost {
    fn read_io(&mut self, port: u16, width: u8) -> u64 {
        unsafe {
            match width {
                1 => x86::inb(port) as u64,
                2 => x86::inw(port) as u64,
                _ => x86::inl(port) as u64,
            }
        }
    }
    fn write_io(&mut self, port: u16, width: u8, value: u64) {
        unsafe {
            match width {
                1 => x86::outb(port, value as u8),
                2 => x86::outw(port, value as u16),
                _ => x86::outl(port, value as u32),
            }
        }
    }
    fn read_mem(&mut self, addr: u64, width: u8) -> u64 {
        let v = self.virt(addr);
        read_width(v as *const u8, width)
    }
    fn write_mem(&mut self, addr: u64, width: u8, value: u64) {
        let v = self.virt(addr);
        write_width(v as *mut u8, width, value)
    }
    fn read_pci(&mut self, seg: u16, bus: u8, dev: u8, func: u8, off: u16, width: u8) -> u64 {
        match self.pci_addr(seg, bus, dev, func, off) {
            Some(v) => read_width(v as *const u8, width),
            None => u64::MAX,
        }
    }
    fn write_pci(&mut self, seg: u16, bus: u8, dev: u8, func: u8, off: u16, width: u8, value: u64) {
        if let Some(v) = self.pci_addr(seg, bus, dev, func, off) {
            write_width(v as *mut u8, width, value)
        }
    }
    fn read_ec(&mut self, address: u8) -> Option<u8> {
        let (data, cmd) = self.ec?;
        if !self.ec_wait(cmd, false) {
            return None;
        }
        outb(cmd, 0x80);
        if !self.ec_wait(cmd, false) {
            return None;
        }
        outb(data, address);
        if !self.ec_wait(cmd, true) {
            return None;
        }
        Some(inb(data))
    }
    fn write_ec(&mut self, address: u8, value: u8) -> bool {
        let Some((data, cmd)) = self.ec else { return false };
        for (port, byte) in [(cmd, 0x81), (data, address), (data, value)] {
            if !self.ec_wait(cmd, false) {
                return false;
            }
            outb(port, byte);
        }
        self.ec_wait(cmd, false)
    }
    fn sleep_ms(&mut self, ms: u64) {
        nap(ms * 1000);
    }
    fn stall_us(&mut self, us: u64) {
        let end = crate::time::now_us() + us;
        while crate::time::now_us() < end {
            core::hint::spin_loop();
        }
    }
    fn timer_100ns(&mut self) -> u64 {
        crate::time::now_us() * 10
    }
    fn debug(&mut self, m: &str) {
        kprintln!("acpi: firmware says {m}");
    }
}

struct State {
    fadt: Fadt,
    dsdt: Vec<u8>,
    ssdts: Vec<Vec<u8>>,
    ecam: Vec<Ecam>,
    channel: Arc<ChannelEnd>,
}

static mut STATE: Option<Box<State>> = None;

/// Starts the ACPI thread; returns the broker's end of its channel.
pub fn start(acpi: &Acpi) -> Option<Arc<ChannelEnd>> {
    let fadt = acpi.fadt.clone()?;
    if acpi.dsdt.is_empty() || fadt.pm1a_evt == 0 || fadt.pm1a_cnt == 0 {
        kprintln!("acpi: no usable FADT/DSDT; no power button or soft-off");
        return None;
    }
    let (kernel, broker) = channel_pair();
    let st = State { fadt, dsdt: acpi.dsdt.clone(), ssdts: acpi.ssdts.clone(), ecam: acpi.ecam.clone(), channel: kernel };
    unsafe { STATE = Some(Box::new(st)) };
    crate::sched::spawn_kernel("acpi", acpi_thread, 0);
    Some(broker)
}

fn send(ch: &ChannelEnd, data: Vec<u8>) {
    let _ = ch.send(Message { data, handles: Vec::new() });
}

/// Small I/O port descriptors (tag 0x47) in a resource template: (min, len).
fn io_ports(crs: &[u8]) -> Vec<(u16, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < crs.len() {
        let tag = crs[i];
        if tag & 0x80 != 0 {
            let len = crs.get(i + 1..i + 3).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize).unwrap_or(0);
            i += 3 + len;
            continue;
        }
        let len = (tag & 7) as usize;
        if tag >> 3 == 0x0F {
            break; // end tag
        }
        if tag >> 3 == 0x08 && len == 7 {
            out.push((u16::from_le_bytes([crs[i + 2], crs[i + 3]]), crs[i + 7]));
        }
        i += 1 + len;
    }
    out
}

extern "C" fn acpi_thread(_: u64) {
    #[allow(static_mut_refs)]
    let st = unsafe { STATE.take() }.expect("acpi state");
    let f = st.fadt.clone();
    let mut host = KernelHost { ecam: st.ecam.clone(), ec: None, pages: BTreeMap::new() };
    let mut aml = Aml::new();
    let t0 = crate::time::now_us();
    if let Err(e) = aml.load_table(&st.dsdt, &mut host) {
        kprintln!("acpi: DSDT didn't load: {}", e.0);
    }
    let mut ssdt_ok = 0;
    for (i, t) in st.ssdts.iter().enumerate() {
        match aml.load_table(t, &mut host) {
            Ok(()) => ssdt_ok += 1,
            Err(e) => kprintln!("acpi: SSDT {i} didn't load: {}", e.0),
        }
    }
    // Tell the firmware we route interrupts through the APIC.
    let _ = aml.evaluate_if("\\_PIC", vec![Value::Integer(1)], &mut host);

    // The embedded controller: its ports from _CRS, then _REG so the
    // firmware starts using it.
    let ec = aml.devices_with_id("PNP0C09", &mut host).into_iter().next();
    let mut ec_gpe = None;
    if let Some(ec) = &ec {
        if let Ok(Value::Buffer(crs)) = aml.evaluate(&format!("{ec}._CRS"), Vec::new(), &mut host) {
            let ports = io_ports(&crs);
            if ports.len() >= 2 {
                host.ec = Some((ports[0].0, ports[1].0));
            }
        }
        ec_gpe = aml.evaluate_if(&format!("{ec}._GPE"), Vec::new(), &mut host).ok().flatten().and_then(|v| v.as_integer());
        let _ = aml.evaluate_if(&format!("{ec}._REG"), vec![Value::Integer(3), Value::Integer(1)], &mut host);
    }
    let inits = aml.initialize(&mut host);

    // \_S5: the sleep type values for soft-off.
    let s5 = match aml.evaluate("\\_S5", Vec::new(), &mut host) {
        Ok(Value::Package(p)) => {
            let a = p.first().and_then(|v| v.as_integer()).unwrap_or(0) as u16;
            let b = p.get(1).and_then(|v| v.as_integer()).unwrap_or(0) as u16;
            Some((a, b))
        }
        _ => None,
    };
    let lids = aml.devices_with_id("PNP0C0D", &mut host);
    let buttons = aml.devices_with_id("PNP0C0C", &mut host);
    let fixed_button = f.flags & (1 << 4) == 0;

    // ACPI mode: the firmware hands events to us instead of SMM.
    if inw(f.pm1a_cnt as u16) & SCI_EN == 0 && f.smi_cmd != 0 && f.acpi_enable != 0 {
        outb(f.smi_cmd as u16, f.acpi_enable);
        let start = crate::time::now_us();
        while inw(f.pm1a_cnt as u16) & SCI_EN == 0 && crate::time::now_us() - start < 3_000_000 {
            core::hint::spin_loop();
        }
    }
    let half = f.pm1_evt_len as u16 / 2;
    if fixed_button {
        outw(f.pm1a_evt as u16, PWRBTN_STS); // clear a stale press
        outw(f.pm1a_evt as u16 + half, inw(f.pm1a_evt as u16 + half) | PWRBTN_STS);
    }
    // GPEs with a handler method (or the EC's) are enabled; the rest stay off.
    let gpe_bytes = f.gpe0_len as u16 / 2;
    let mut enabled = 0;
    for n in 0..gpe_bytes * 8 {
        let has = aml.exists(&format!("\\_GPE._L{n:02X}")) || aml.exists(&format!("\\_GPE._E{n:02X}")) || ec_gpe == Some(n as u64);
        if has && f.gpe0 != 0 {
            let en = f.gpe0 as u16 + gpe_bytes + n / 8;
            outb(f.gpe0 as u16 + n / 8, 1 << (n % 8)); // clear status
            outb(en, inb(en) | 1 << (n % 8));
            enabled += 1;
        }
    }
    let mut lid_open = lids.first().and_then(|l| aml.evaluate(&format!("{l}._LID"), Vec::new(), &mut host).ok()).and_then(|v| v.as_integer()).map(|v| v != 0);
    let summary = format!(
        "{} objects ({} SSDT{}), {} _INI, {}, power button {}, {} lid{}, EC {}, {enabled} GPE{} enabled, loaded in {} ms",
        aml.len(),
        ssdt_ok,
        if ssdt_ok == 1 { "" } else { "s" },
        inits,
        match s5 {
            Some((a, b)) => format!("\\_S5 = {a}/{b}"),
            None => String::from("no \\_S5 (soft-off unavailable)"),
        },
        if fixed_button { "fixed" } else { "control-method" },
        lids.len(),
        match lid_open {
            Some(true) => " (open)",
            Some(false) => " (closed)",
            None => "",
        },
        match (&ec, host.ec) {
            (Some(p), Some((d, c))) => format!("{p} at {d:#x}/{c:#x}"),
            (Some(p), None) => format!("{p} (no ports)"),
            _ => String::from("none"),
        },
        if enabled == 1 { "" } else { "s" },
        (crate::time::now_us() - t0) / 1000
    );
    kprintln!("acpi: {summary}");
    if !aml.unsupported.is_empty() {
        kprintln!("acpi: unsupported in executed code: {}", aml.unsupported.join(", "));
    }
    send(&st.channel, Writer::new(msg::READY).str(msg::TEXT, &summary).finish());
    if let Some(open) = lid_open {
        send(&st.channel, Writer::new(msg::LID).u8(msg::FLAG, open as u8).finish());
    }

    loop {
        nap(POLL_US);
        // The fixed power button.
        if fixed_button && inw(f.pm1a_evt as u16) & PWRBTN_STS != 0 {
            outw(f.pm1a_evt as u16, PWRBTN_STS);
            kprintln!("acpi: power button");
            send(&st.channel, Writer::new(msg::BUTTON).finish());
        }
        // General-purpose events.
        if f.gpe0 != 0 {
            for byte in 0..gpe_bytes {
                let sts = inb(f.gpe0 as u16 + byte);
                let en = inb(f.gpe0 as u16 + gpe_bytes + byte);
                let pending = sts & en;
                for bit in 0..8 {
                    if pending & (1 << bit) == 0 {
                        continue;
                    }
                    let n = byte * 8 + bit;
                    let clear = || outb(f.gpe0 as u16 + byte, 1 << bit);
                    if ec_gpe == Some(n as u64) {
                        clear();
                        for _ in 0..16 {
                            let q = host.ec_query();
                            if q == 0 {
                                break;
                            }
                            if let Some(ec) = &ec {
                                if let Err(e) = aml.evaluate_if(&format!("{ec}._Q{q:02X}"), Vec::new(), &mut host) {
                                    kprintln!("acpi: EC query {q:#x}: {}", e.0);
                                }
                            }
                        }
                    } else if aml.exists(&format!("\\_GPE._E{n:02X}")) {
                        clear();
                        if let Err(e) = aml.evaluate(&format!("\\_GPE._E{n:02X}"), Vec::new(), &mut host) {
                            kprintln!("acpi: GPE {n:#x}: {}", e.0);
                        }
                    } else {
                        if let Err(e) = aml.evaluate_if(&format!("\\_GPE._L{n:02X}"), Vec::new(), &mut host) {
                            kprintln!("acpi: GPE {n:#x}: {}", e.0);
                        }
                        clear();
                    }
                }
            }
        }
        // What the firmware's code asked to tell us.
        for (path, value) in core::mem::take(&mut aml.notifications) {
            if lids.contains(&path) && value == 0x80 {
                let open = aml.evaluate(&format!("{path}._LID"), Vec::new(), &mut host).ok().and_then(|v| v.as_integer()).map(|v| v != 0);
                if let Some(open) = open {
                    if lid_open != Some(open) {
                        lid_open = Some(open);
                        kprintln!("acpi: lid {}", if open { "opened" } else { "closed" });
                        send(&st.channel, Writer::new(msg::LID).u8(msg::FLAG, open as u8).finish());
                    }
                }
            } else if buttons.contains(&path) && value == 0x80 {
                kprintln!("acpi: power button");
                send(&st.channel, Writer::new(msg::BUTTON).finish());
            } else {
                // Device checks, thermal changes, docks...: not acted on yet.
                kprintln!("acpi: firmware notified {path} ({value:#x})");
            }
        }
        // The broker's requests.
        while let Ok(m) = st.channel.recv(4096, 0) {
            match Reader::new(&m.data).map(|r| r.kind) {
                Some(msg::OFF) => power_off(&f, s5, &mut aml, &mut host),
                Some(msg::REBOOT) => reboot(&f),
                _ => {}
            }
        }
    }
}

fn power_off(f: &Fadt, s5: Option<(u16, u16)>, aml: &mut Aml, host: &mut KernelHost) {
    let Some((a, b)) = s5 else {
        kprintln!("acpi: can't switch off: no \\_S5");
        return;
    };
    let _ = aml.evaluate_if("\\_PTS", vec![Value::Integer(5)], host);
    kprintln!("acpi: entering S5 (soft-off)");
    unsafe { x86::cli() };
    let cnt = |port: u32, typ: u16| {
        if port != 0 {
            let v = inw(port as u16) & !(7 << 10 | SLP_EN);
            outw(port as u16, v | typ << 10 | SLP_EN);
        }
    };
    cnt(f.pm1a_cnt, a);
    cnt(f.pm1b_cnt, b);
    loop {
        x86::hlt();
    }
}

fn reboot(f: &Fadt) {
    kprintln!("acpi: restarting");
    unsafe { x86::cli() };
    if let Some((space, addr, value)) = f.reset {
        match space {
            1 => outb(addr as u16, value),
            0 => unsafe { (map_mmio(addr, 1, Cache::Uncached) as *mut u8).write_volatile(value) },
            _ => {}
        }
    }
    outb(0xCF9, 0x0E); // the chipset's reset control register
    outb(0x64, 0xFE); // and the keyboard controller, as a last resort
    loop {
        x86::hlt();
    }
}
