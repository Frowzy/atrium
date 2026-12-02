//! Keel: Atrium's capability microkernel.
//!
//! Boot sequence: memory → ACPI → Keel's own page tables → descriptor tables
//! and per-CPU state → APIC and timers → first frame → application
//! processors → scheduler.
#![no_std]
#![no_main]
#![allow(dead_code)] // pieces used by later checkpoints

extern crate alloc;

mod acpi;
mod arch;
mod cpu;
mod display;
mod fwcfg;
mod init;
mod ioapic;
mod loader;
mod log;
mod mem;
mod object;
mod pci;
mod power;
mod process;
mod random;
mod sched;
mod smp;
mod sync;
mod syscall;
mod time;
mod trap;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use arch::apic;
use bootinfo::{BootInfo, MAGIC, VERSION};

#[unsafe(no_mangle)]
pub extern "sysv64" fn keel_entry(info: &'static BootInfo) -> ! {
    let entry_tsc = x86::rdtsc();
    unsafe { x86::serial::init() };
    kprintln!("Keel starting");
    if info.magic != MAGIC || info.version != VERSION {
        panic!("boot info magic/version mismatch");
    }

    mem::init(info);
    // Own descriptor tables first, so every later fault is reported.
    let tables = arch::gdt::CpuTables::new();
    let tables_ptr: *mut arch::gdt::CpuTables = tables;
    unsafe { (*tables_ptr).load() };
    arch::idt::init();
    arch::idt::load();
    // ACPI tables live in firmware memory that only Ignition's map covers.
    let acpi = match acpi::parse(info.rsdp_phys) {
        Ok(a) => a,
        Err(e) => panic!("ACPI: {e}"),
    };
    mem::paging::init_kernel_space(info);
    kprintln!("own page tables active (W^X kernel, NX direct map)");
    cpu::enable_sse();
    cpu::enable_protections();
    syscall::init_cpu();
    sched::init_fpu_template();

    apic::disable_legacy_pic();
    apic::enable(acpi.lapic_address);
    let bsp = cpu::install(0, apic::id(), unsafe { &mut *tables_ptr });
    sched::adopt_boot_context(bsp, "idle");

    let tsc_hz = time::calibrate_tsc();
    let now = time::init_wall_clock(acpi.century_register);
    let apic_per_ms = apic::calibrate_timer();
    kprintln!(
        "{} CPUs in MADT; TSC {} MHz; APIC timer {} kHz ({}); {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        acpi.enabled_cpus(),
        tsc_hz / 1_000_000,
        apic_per_ms,
        if apic::is_x2apic() { "x2APIC" } else { "xAPIC" },
        now.year,
        now.month,
        now.day,
        now.hour,
        now.minute,
        now.second
    );

    let image = match info.boot_slot {
        0 | 1 => {
            let n = info.image_version.iter().position(|b| *b == 0).unwrap_or(32);
            let v = core::str::from_utf8(&info.image_version[..n]).unwrap_or("?");
            format!("slot {} ({v}, signed){}", if info.boot_slot == 0 { "A" } else { "B" }, if info.fell_back != 0 { ", after the other slot failed its checks" } else { "" })
        }
        _ => String::from("dev files on the ESP (unsigned)"),
    };
    kprintln!("system image: {image}");
    let loader_ms = time::tsc_to_us(info.handoff_tsc.saturating_sub(info.loader_start_tsc)) / 1000;
    let keel_ms = time::tsc_to_us(x86::rdtsc().saturating_sub(entry_tsc)) / 1000;
    draw_boot_frame(info, &acpi, now, loader_ms, keel_ms);
    let fb = info.framebuffer;
    let sys = init::SysInfo {
        rows: vec![
            ("sys.cpus", format!("{} (ACPI MADT)", acpi.enabled_cpus())),
            ("sys.memory", format!("{} MiB usable", mem::stats().usable >> 20)),
            ("sys.display", format!("{}×{}", fb.width, fb.height)),
            ("sys.firmware", info.firmware_vendor().to_string()),
            ("sys.boot", format!("Ignition {loader_ms} ms · Keel {keel_ms} ms")),
            ("sys.image", image.clone()),
        ],
        power: None,
        boot_key: info.signing_key,
        image: image.clone(),
        tpm: acpi.tpm_crb,
        ps2: None,
    };

    smp::start_aps(&acpi);
    apic::start_timer(sched::TICK_MS);
    let stats = mem::stats();
    kprintln!("Keel up: {} CPUs, {} MiB", cpu::online_count(), stats.usable >> 20);

    let devices = pci::enumerate(&acpi);
    for d in &devices {
        kprintln!(
            "pci {:02x}:{:02x}.{} {:04x}:{:04x} {}{}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            pci::describe(d),
            if d.msix.is_some() { " (MSI-X)" } else { "" }
        );
    }
    let mut sys = sys;
    sys.power = power::start(&acpi);
    // An i8042 answers on port 0x64 (absent, the bus floats to 0xFF).
    if unsafe { x86::inb(0x64) } != 0xFF {
        if let Ok(irq) = object::allocate_interrupt() {
            match ioapic::route_isa(&acpi, 1, irq.vector, cpu::all()[0].apic_id) {
                Ok(gsi) => {
                    kprintln!("PS/2 controller present: IRQ 1 (GSI {gsi}) → vector {:#x}", irq.vector);
                    sys.ps2 = Some(irq);
                }
                Err(e) => kprintln!("PS/2 controller present, but {e}"),
            }
        }
    }
    init::start(info, &devices, sys);
    unsafe { x86::cli() };
    sched::idle_loop()
}

fn draw_boot_frame(info: &BootInfo, acpi: &acpi::Acpi, now: time::DateTime, loader_ms: u64, keel_ms: u64) {
    if info.has_framebuffer == 0 {
        kprintln!("no framebuffer; running headless");
        return;
    }
    let fb = info.framebuffer;
    let mut display = display::Display::new(fb);
    let mut fonts = ui::Fonts::for_screen(fb.width as i32, fb.height as i32);
    let mem_stats = mem::stats();
    let model = ui::Model {
        workstreams: vec!["Spark".to_string()],
        active: 0,
        clock: format!("{:02}:{:02} UTC", now.hour, now.minute),
        messages: vec![
            ui::Message {
                speaker: ui::Speaker::Claude,
                text: "Hi, I'm Claude. This is Atrium M0 “Spark”: every pixel here was drawn by code written from \
                       scratch, from the bootloader up."
                    .to_string(),
            },
            ui::Message {
                speaker: ui::Speaker::System,
                text: "Keel is up. Coming next: the kernel core and input, then networking, then TLS — and then you \
                       can talk to Claude right here."
                    .to_string(),
            },
        ],
        cards: vec![ui::Card {
            title: "Keel".to_string(),
            rows: vec![
                ("CPUs".to_string(), format!("{} (ACPI MADT)", acpi.enabled_cpus())),
                ("Memory".to_string(), format!("{} MiB usable", mem_stats.usable >> 20)),
                ("Display".to_string(), format!("{}×{}", fb.width, fb.height)),
                ("Firmware".to_string(), info.firmware_vendor().to_string()),
                ("Boot".to_string(), format!("Ignition {loader_ms} ms · Keel {keel_ms} ms")),
            ],
            table: None,
            pinned: false,
            caret: None,
        }],
        prompt: String::new(),
        cursor: 0,
        prompt_focused: false,
        placeholder: "ask anything, or type @ to reference something…".to_string(),
        seal_grants: "Claude may: nothing yet · network: offline".to_string(),
        seal_status: "0 tasks".to_string(),
        streaming: false,
        timeline: vec![],
        cursor_mark: None,
        status: String::new(),
    };
    ui::render(&model, &mut fonts, &mut display.surface());
    display.present();
}
