//! Keel's init role for M0: start the servers in the boot bundle and wire
//! them together by handing each one exactly the capabilities it needs.
//!
//!   inputd    ← virtio-input device       → "events"  → conductor "input"
//!   conductor → "ui" → glass ← framebuffer
//!   warden    → "seal" → glass        (only the broker draws the Seal and canvas)
//!   inputd    → "chord" → warden      (the consent chord bypasses the conductor)
//!   warden    ↔ vaultd "client0"; conductor ↔ warden "shell"; warden → mediad "export"
//!   netd      ← virtio-net device (checkpoint 3)
//!   usbd      ← xHCI controller; "keys" → inputd, "media"/"blocks" → mediad

use crate::kprintln;
use crate::loader::{self, BundleEntry};
use crate::mem::paging::Cache;
use crate::object::{Handle, MemoryObject, Object, channel_pair, rights};
use crate::pci::PciDevice;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use bootinfo::{BootInfo, pixel_format};

/// Facts about the machine shown on the conductor's Keel card.
pub struct SysInfo {
    pub rows: Vec<(&'static str, String)>,
    /// The ACPI thread's channel (power button, lid, switching off), for the broker.
    pub power: Option<Arc<crate::object::ChannelEnd>>,
    /// The key updates must be signed with, and what is running now.
    pub boot_key: [u8; 32],
    pub image: String,
    /// The TPM's CRB page, for vaultd (which seals the Vault's key to it).
    pub tpm: Option<u64>,
    /// An i8042 PS/2 controller (a laptop's built-in keyboard): its IRQ 1.
    pub ps2: Option<Arc<crate::object::Interrupt>>,
}

fn find<'a>(bundle: &'a [BundleEntry], name: &str) -> Option<&'a BundleEntry> {
    bundle.iter().find(|e| e.name == name)
}

fn channel_handles() -> (Handle, Handle) {
    let (a, b) = channel_pair();
    (Handle::new(Object::Channel(a), rights::ALL), Handle::new(Object::Channel(b), rights::ALL))
}

fn device_handle(d: &Arc<PciDevice>) -> Option<Handle> {
    if !d.claim() {
        return None;
    }
    d.enable();
    Some(Handle::new(Object::Device(d.clone()), rights::ALL))
}

fn start_one(bundle: &[BundleEntry], name: &str, handles: Vec<(&str, Handle)>, config: Vec<(&str, Vec<u8>)>) {
    match find(bundle, name) {
        Some(e) => match loader::spawn(name, e.data, handles, config, false) {
            Ok(p) => kprintln!("started {name} (pid {})", p.pid),
            Err(err) => kprintln!("cannot start {name}: {err}"),
        },
        None => kprintln!("{name} is not in the boot bundle"),
    }
}

pub fn start(info: &BootInfo, devices: &[Arc<PciDevice>], sys: SysInfo) {
    let bundle = loader::bundle(info);
    let names: Vec<&str> = bundle.iter().map(|e| e.name).collect();
    kprintln!("boot bundle: {}", names.join(", "));

    let (ui_glass, ui_conductor) = channel_handles();
    let (seal_glass, seal_warden) = channel_handles();
    let (chord_driver, chord_warden) = channel_handles();
    let (shell_warden, shell_conductor) = channel_handles();
    let (export_warden, export_mediad) = channel_handles();
    let (events_driver, events_conductor) = channel_handles();
    let (sockets_netd, sockets_conductor) = channel_handles();
    let (vault_server, vault_warden) = channel_handles();
    let (vault_server_media, vault_media) = channel_handles();
    let (media_events, media_conductor) = channel_handles();
    let (keys_usbd, keys_inputd) = channel_handles();
    let (usbmedia_usbd, usbmedia_mediad) = channel_handles();
    let (blocks_usbd, blocks_mediad) = channel_handles();
    let xhci = devices.iter().find(|d| (d.class, d.subclass, d.prog_if) == (0x0C, 0x03, 0x30));

    // glass: the framebuffer, write-combined.
    if info.has_framebuffer != 0 {
        let fb = info.framebuffer;
        let bytes = (fb.stride as u64 * fb.height as u64 * 4).max(fb.size);
        let mem = MemoryObject::device(fb.phys_base, bytes, Cache::WriteCombining);
        let fb_handle = Handle::new(Object::Memory(mem), rights::READ | rights::WRITE | rights::MAP);
        let format = if fb.format == pixel_format::RGBX { "rgbx" } else { "bgrx" };
        start_one(
            &bundle,
            "glass",
            vec![("fb", fb_handle), ("ui", ui_glass), ("seal", seal_glass)],
            vec![
                ("width", alloc::format!("{}", fb.width).into_bytes()),
                ("height", alloc::format!("{}", fb.height).into_bytes()),
                ("stride", alloc::format!("{}", fb.stride).into_bytes()),
                ("format", format.as_bytes().to_vec()),
            ],
        );
    }

    // inputd: the first virtio keyboard, and USB keyboards through usbd.
    let virtio_kbd = devices.iter().find(|d| d.vendor == 0x1AF4 && d.device == 0x1052).and_then(device_handle);
    if virtio_kbd.is_some() || xhci.is_some() || sys.ps2.is_some() {
        let mut h = vec![("events", events_driver), ("chord", chord_driver)];
        if let Some(dev) = virtio_kbd {
            h.push(("device", dev));
        }
        if xhci.is_some() {
            h.push(("usb", keys_inputd));
        }
        // The PS/2 controller: its data and command ports, and IRQ 1. Only these.
        if let Some(irq) = sys.ps2.clone() {
            h.push(("ps2.data", Handle::new(Object::IoPorts { base: 0x60, len: 1 }, rights::READ | rights::WRITE)));
            h.push(("ps2.cmd", Handle::new(Object::IoPorts { base: 0x64, len: 1 }, rights::READ | rights::WRITE)));
            h.push(("ps2.irq", Handle::new(Object::Interrupt(irq), rights::READ)));
        }
        start_one(&bundle, "inputd", h, vec![]);
    } else {
        kprintln!("no keyboard found (virtio or USB); input disabled");
    }

    // usbd: the xHCI controller (USB keyboards and sticks).
    if let Some(dev) = xhci.and_then(|d| device_handle(d)) {
        start_one(&bundle, "usbd", vec![("device", dev), ("keys", keys_usbd), ("media", usbmedia_usbd), ("blocks", blocks_usbd)], vec![]);
    }

    let mut conductor_handles = vec![("ui", ui_conductor), ("input", events_conductor)];

    // vaultd: an NVMe disk holds the Vault if there is one, else the first
    // modern virtio disk. The next virtio disk is the USB-stick stand-in.
    let mut disks: Vec<&Arc<PciDevice>> = devices.iter().filter(|d| d.vendor == 0x1AF4 && d.device == 0x1042).collect();
    if let Some(n) = devices.iter().find(|d| d.class == 0x01 && d.subclass == 0x08) {
        kprintln!("NVMe controller {:04x}:{:04x} holds the Vault", n.vendor, n.device);
        disks.insert(0, n);
    }
    let have_vault = match disks.first().and_then(|d| device_handle(d)) {
        Some(dev) => {
            // Dev builds may ask for an encrypted Vault on a fresh disk.
            let mut vcfg: Vec<(&str, Vec<u8>)> = vec![];
            if crate::fwcfg::file("opt/atrium/encrypt").is_some() {
                vcfg.push(("vault.encrypt", b"1".to_vec()));
            }
            // Dev only: print a new Vault's recovery key to the log, for tests.
            if crate::fwcfg::file("opt/atrium/show-recovery").is_some() {
                vcfg.push(("vault.show-recovery", b"1".to_vec()));
            }
            let mut vh = vec![("device", dev), ("client0", vault_server), ("client1", vault_server_media)];
            if let Some(ctrl) = sys.tpm {
                let page = ctrl & !0xFFF;
                let mem = MemoryObject::device(page, 0x1000, Cache::Uncached);
                vh.push(("tpm", Handle::new(Object::Memory(mem), rights::READ | rights::WRITE | rights::MAP)));
                vcfg.push(("tpm.phys", alloc::format!("{page:x}").into_bytes()));
                kprintln!("TPM 2.0 (CRB) at {page:#x}: for vaultd");
            }
            start_one(&bundle, "vaultd", vh, vcfg);
            // The broker is the only holder of the Vault channel the shell
            // uses; the conductor gets a channel to the broker instead.
            let mut warden = vec![("vault", vault_warden), ("seal", seal_warden), ("chord", chord_warden), ("shell", shell_warden)];
            if let Some(p) = sys.power.clone() {
                warden.push(("power", Handle::new(Object::Channel(p), rights::ALL)));
            }
            // Exports to the stick are external effects: only the broker,
            // after the Seal, can ask mediad for them.
            if disks.len() > 1 || xhci.is_some() {
                warden.push(("media", export_warden));
            }
            // Skills run in processes of their own, started from weftrun.
            if let Some(e) = find(&bundle, "weftrun") {
                warden.push(("skills", Handle::new(Object::Launcher { name: e.name, image: e.data }, rights::ALL)));
            }
            let wcfg = vec![("boot.key", sys.boot_key.to_vec()), ("boot.image", sys.image.clone().into_bytes())];
            start_one(&bundle, "warden", warden, wcfg);
            conductor_handles.push(("warden", shell_conductor));
            true
        }
        None => {
            kprintln!("no Vault disk found; nothing will persist");
            false
        }
    };

    // mediad: USB sticks through usbd; in QEMU, a second virtio disk can
    // stand in for one.
    if have_vault {
        let stick = disks.get(1).and_then(|d| device_handle(d));
        if stick.is_some() || xhci.is_some() {
            let mut h = vec![("vault", vault_media), ("events", media_events), ("export", export_mediad)];
            if let Some(dev) = stick {
                h.push(("device", dev));
            } else {
                h.push(("usb", usbmedia_mediad));
                h.push(("blocks", blocks_mediad));
            }
            start_one(&bundle, "mediad", h, vec![]);
            conductor_handles.push(("media", media_conductor));
        }
    }

    // netd: the first virtio network card, else an Intel Ethernet card
    // (netd drives the igb family: 82576, I210, I225/I226).
    let nic = devices
        .iter()
        .find(|d| d.vendor == 0x1AF4 && d.device == 0x1041)
        .or_else(|| devices.iter().find(|d| d.vendor == 0x8086 && d.class == 0x02 && d.subclass == 0x00));
    match nic.and_then(device_handle) {
        Some(dev) => {
            start_one(&bundle, "netd", vec![("device", dev), ("sockets", sockets_netd)], vec![]);
            conductor_handles.push(("net", sockets_conductor));
        }
        None => kprintln!("no network card found; offline"),
    }

    // conductor: talks to glass, receives input, uses the network. Dev builds
    // may pass a TLS root bundle and an API key through fw_cfg.
    let mut config: Vec<(&str, Vec<u8>)> = sys.rows.iter().map(|(k, v)| (*k, v.clone().into_bytes())).collect();
    let roots = crate::fwcfg::file("opt/atrium/ca");
    let key = crate::fwcfg::file("opt/atrium/api-key");
    kprintln!("fw_cfg: TLS roots {}, API key {}", crate::fwcfg::describe(&roots), if key.is_some() { "present" } else { "absent" });
    if let Some(r) = roots {
        config.push(("tls.roots", r));
    }
    if let Some(k) = key {
        config.push(("api.key", k));
    }
    // Dev-only: point the Claude link at a mock server.
    for (file, name) in [("opt/atrium/api-host", "api.host"), ("opt/atrium/api-addr", "api.addr")] {
        if let Some(v) = crate::fwcfg::file(file) {
            config.push((name, v));
        }
    }
    start_one(&bundle, "conductor", conductor_handles, config);
}
