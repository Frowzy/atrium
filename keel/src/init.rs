//! Keel's init role for M0: start the servers in the boot bundle and wire
//! them together by handing each one exactly the capabilities it needs.
//!
//!   inputd    ← virtio-input device       → "events"  → conductor "input"
//!   conductor → "ui" → glass ← framebuffer
//!   warden    → "seal" → glass        (only the broker draws the Seal and canvas)
//!   inputd    → "chord" → warden      (the consent chord bypasses the conductor)
//!   warden    ↔ vaultd "client0"; conductor ↔ warden "shell"; warden → mediad "export"
//!   netd      ← virtio-net device (checkpoint 3)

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
        Some(e) => match loader::spawn(name, e.data, handles, config) {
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

    // inputd: the first virtio keyboard.
    match devices.iter().find(|d| d.vendor == 0x1AF4 && d.device == 0x1052).and_then(device_handle) {
        Some(dev) => start_one(&bundle, "inputd", vec![("device", dev), ("events", events_driver), ("chord", chord_driver)], vec![]),
        None => kprintln!("no virtio keyboard found; input disabled"),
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
            start_one(&bundle, "vaultd", vec![("device", dev), ("client0", vault_server), ("client1", vault_server_media)], vcfg);
            // The broker is the only holder of the Vault channel the shell
            // uses; the conductor gets a channel to the broker instead.
            let mut warden = vec![("vault", vault_warden), ("seal", seal_warden), ("chord", chord_warden), ("shell", shell_warden)];
            // Exports to the stick are external effects: only the broker,
            // after the Seal, can ask mediad for them.
            if disks.len() > 1 {
                warden.push(("media", export_warden));
            }
            start_one(&bundle, "warden", warden, vec![]);
            conductor_handles.push(("warden", shell_conductor));
            true
        }
        None => {
            kprintln!("no Vault disk found; nothing will persist");
            false
        }
    };

    // mediad: a second disk stands in for removable media (a USB stick).
    if have_vault {
        if let Some(dev) = disks.get(1).and_then(|d| device_handle(d)) {
            start_one(&bundle, "mediad", vec![("device", dev), ("vault", vault_media), ("events", media_events), ("export", export_mediad)], vec![]);
            conductor_handles.push(("media", media_conductor));
        }
    }

    // netd: the first virtio network card.
    match devices.iter().find(|d| d.vendor == 0x1AF4 && d.device == 0x1041).and_then(device_handle) {
        Some(dev) => {
            start_one(&bundle, "netd", vec![("device", dev), ("sockets", sockets_netd)], vec![]);
            conductor_handles.push(("net", sockets_conductor));
        }
        None => kprintln!("no virtio network card found; offline"),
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
