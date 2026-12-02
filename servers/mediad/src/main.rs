//! mediad: removable media. Reads the FAT volume on a USB stick (through
//! usbd) or on a virtio disk standing in for one, and imports its files into
//! the Vault as typed objects.
//! Foreign filesystems are parsed here, in their own process, never in vaultd.
#![no_std]
#![no_main]

extern crate alloc;


use alloc::string::String;
use alloc::vec::Vec;
use fat::{Disk, Volume};
use rt::proto::{Reader, Writer, media as msg, usb};
use rt::vault::VaultClient;
use rt::{Bootstrap, Error, Handle, println};
use virtio::blk::Blk;

rt::entry!(main);

/// Largest file content stored in M1 (bigger files keep metadata only).
const MAX_CONTENT: usize = 2 << 20;
const BATCH: usize = 32;

/// The medium's blocks: a virtio disk (QEMU's stand-in) or a USB stick
/// through usbd.
enum MediaDisk {
    Virtio(Blk),
    Usb(UsbDisk),
}

/// Block I/O as requests to usbd, which owns the USB controller.
struct UsbDisk {
    ch: Handle,
    next: u32,
}

impl UsbDisk {
    fn call(&mut self, w: Writer) -> Result<Vec<u8>, fat::Error> {
        self.next = self.next.wrapping_add(1);
        let req = self.next;
        rt::send(self.ch, &w.u32(usb::REQ, req).finish(), &[]).map_err(|_| fat::Error::Io)?;
        loop {
            let (data, _) = rt::recv(self.ch).map_err(|_| fat::Error::Io)?;
            let Some(r) = Reader::new(&data) else { continue };
            if r.u32(usb::REQ) != Some(req) {
                continue; // a late reply to an abandoned request
            }
            if r.str(usb::ERROR).is_some() {
                return Err(fat::Error::Io);
            }
            return Ok(r.get(usb::DATA_FIELD).unwrap_or(&[]).to_vec());
        }
    }
}

impl Disk for MediaDisk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), fat::Error> {
        match self {
            MediaDisk::Virtio(b) => b.read(sector, buf).map_err(|_| fat::Error::Io),
            MediaDisk::Usb(u) => {
                for (i, chunk) in buf.chunks_mut(usb::MAX_IO).enumerate() {
                    let at = sector + (i * usb::MAX_IO / 512) as u64;
                    let w = Writer::new(usb::READ).u64(usb::SECTOR, at).u32(usb::COUNT, chunk.len().div_ceil(512) as u32);
                    let data = u.call(w)?;
                    if data.len() < chunk.len() {
                        return Err(fat::Error::Io);
                    }
                    chunk.copy_from_slice(&data[..chunk.len()]);
                }
                Ok(())
            }
        }
    }
}

impl fat::DiskMut for MediaDisk {
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), fat::Error> {
        match self {
            MediaDisk::Virtio(b) => b.write(sector, buf).map_err(|_| fat::Error::Io),
            MediaDisk::Usb(u) => {
                for (i, chunk) in buf.chunks(usb::MAX_IO).enumerate() {
                    let at = sector + (i * usb::MAX_IO / 512) as u64;
                    u.call(Writer::new(usb::WRITE).u64(usb::SECTOR, at).bytes(usb::DATA_FIELD, chunk))?;
                }
                Ok(())
            }
        }
    }
    fn flush(&mut self) -> Result<(), fat::Error> {
        match self {
            MediaDisk::Virtio(b) => b.flush().map_err(|_| fat::Error::Io),
            MediaDisk::Usb(u) => u.call(Writer::new(usb::FLUSH)).map(|_| ()),
        }
    }
}

/// "YYYY-MM-DDTHH:MM:SS" → FAT's (y, m, d, h, mi, s).
fn stamp(iso: &str) -> (u16, u8, u8, u8, u8, u8) {
    let n = |a: usize, b: usize| iso.get(a..b).and_then(|s| s.parse().ok()).unwrap_or(0);
    let y = n(0, 4) as u16;
    if y < 1980 {
        return (2026, 1, 1, 0, 0, 0);
    }
    (y, n(5, 7).max(1) as u8, n(8, 10).max(1) as u8, n(11, 13) as u8, n(14, 16) as u8, n(17, 19) as u8)
}

fn main(mut boot: Bootstrap) {
    let events = boot.take("events").expect("no events channel");
    let mut vault = VaultClient::new(boot.take("vault").expect("no vault channel"));
    // The broker's channel: approved exports only (it holds the Seal).
    let export = boot.take("export");
    // A virtio disk standing in for a stick (dev builds), or real USB
    // sticks from usbd, which come and go.
    let dev = boot.take("device");
    let usb_events = boot.take("usb");
    let usb_blocks = boot.take("blocks");

    if let Some(dev) = dev {
        let mut blk = match Blk::open(dev) {
            Ok(b) => b,
            Err(e) => {
                println!("mediad: device setup failed: {e:?}");
                return;
            }
        };
        let serial = blk.id();
        serve(MediaDisk::Virtio(blk), &serial, events, export, None, &mut vault);
        return;
    }
    let (Some(usb_events), Some(usb_blocks)) = (usb_events, usb_blocks) else {
        println!("mediad: no media to serve");
        return;
    };
    println!("mediad: waiting for USB sticks");
    let waits: Vec<Handle> = core::iter::once(usb_events).chain(export).collect();
    loop {
        // Between sticks: exports fail plainly.
        let Ok(which) = rt::wait(&waits, None) else { return };
        while let Ok((data, _)) = rt::try_recv(waits[which]) {
            let Some(r) = Reader::new(&data) else { continue };
            match r.kind {
                usb::ATTACHED if which == 0 => {
                    let serial = r.string(usb::SERIAL);
                    let disk = MediaDisk::Usb(UsbDisk { ch: usb_blocks, next: 0 });
                    serve(disk, &serial, events, export, Some(usb_events), &mut vault);
                }
                msg::EXPORT_END if which == 1 => {
                    let w = Writer::new(msg::EXPORT_DONE).u32(msg::REQ, r.u32(msg::REQ).unwrap_or(0)).u64(msg::DONE, 0).str(msg::ERROR, "no USB stick is plugged in");
                    let _ = rt::send(waits[1], &w.finish(), &[]);
                }
                _ => {}
            }
        }
    }
}

/// Serves one medium until it goes away (USB) or forever (virtio).
fn serve(disk: MediaDisk, serial: &str, events: Handle, export: Option<Handle>, usb_events: Option<Handle>, vault: &mut VaultClient) {
    let serial = String::from(serial);
    let mut vol = match Volume::open(disk) {
        Ok(v) => v,
        Err(e) => {
            println!("mediad: {serial:?} has no readable FAT volume: {e:?}");
            let m = Writer::new(msg::MEDIUM).str(msg::SERIAL, &serial).str(msg::ERROR, "unreadable medium").finish();
            let _ = rt::send(events, &m, &[]);
            wait_for_removal(usb_events);
            return;
        }
    };
    let entries = match vol.walk() {
        Ok(e) => e,
        Err(e) => {
            println!("mediad: cannot list {serial:?}: {e:?}");
            wait_for_removal(usb_events);
            return;
        }
    };
    let files: Vec<&fat::Entry> = entries.iter().filter(|e| !e.is_dir).collect();
    let bytes: u64 = files.iter().map(|e| e.size as u64).sum();
    let label = if vol.label.is_empty() || vol.label == "NO NAME" { serial.clone() } else { vol.label.clone() };
    println!("mediad: medium {serial:?} ({:?}, label {label:?}): {} files, {} KiB", vol.fat_type(), files.len(), bytes / 1024);
    let update = files.iter().find(|e| e.path.eq_ignore_ascii_case(msg::UPDATE_FILE)).map(|e| e.size as u64);
    let mut m = Writer::new(msg::MEDIUM)
        .str(msg::SERIAL, &serial)
        .str(msg::LABEL, &label)
        .u64(msg::FILES, files.len() as u64)
        .u64(msg::BYTES, bytes);
    if let Some(size) = update {
        m = m.u64(msg::UPDATE, size);
    }
    let _ = rt::send(events, &m.finish(), &[]);

    let channels: Vec<Handle> = core::iter::once(events).chain(export).chain(usb_events).collect();
    let export_at = export.map(|_| 1);
    let usb_at = usb_events.map(|_| channels.len() - 1);
    let (mut written, mut failed): (u64, Option<String>) = (0, None);
    loop {
        let Ok(which) = rt::wait(&channels, None) else { return };
        loop {
            match rt::try_recv(channels[which]) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    let req = r.u32(msg::REQ).unwrap_or(0);
                    if Some(which) == usb_at {
                        if r.kind == usb::DETACHED {
                            println!("mediad: {serial:?} was removed");
                            let m = Writer::new(msg::REMOVED).str(msg::SERIAL, &serial).str(msg::LABEL, &label).finish();
                            let _ = rt::send(events, &m, &[]);
                            return;
                        }
                        continue;
                    }
                    match r.kind {
                        msg::IMPORT if which == 0 => {
                            let cause = r.string(msg::CAUSE);
                            import(&mut vol, &files, vault, events, req, &cause, &serial);
                        }
                        msg::EXPORT_FILE if Some(which) == export_at => {
                            if failed.is_none() {
                                match vol.create(&r.string(msg::PATH), r.get(msg::CONTENT).unwrap_or(&[]), stamp(&r.string(msg::MODIFIED))) {
                                    Ok(_) => written += 1,
                                    Err(e) => failed = Some(alloc::format!("{e:?}")),
                                }
                            }
                        }
                        msg::READ_FILE if Some(which) == export_at => {
                            // The broker wants an update image off the stick.
                            let path = r.string(msg::PATH);
                            let ch = channels[which];
                            match files.iter().find(|e| e.path.eq_ignore_ascii_case(&path)).map(|e| vol.read(e, 64 << 20)) {
                                Some(Ok(data)) => {
                                    for (i, chunk) in data.chunks(1 << 20).enumerate() {
                                        let w = Writer::new(msg::FILE_DATA).u32(msg::REQ, req).u64(msg::OFFSET, (i << 20) as u64).bytes(msg::CONTENT, chunk);
                                        let _ = rt::send(ch, &w.finish(), &[]);
                                    }
                                    let _ = rt::send(ch, &Writer::new(msg::FILE_END).u32(msg::REQ, req).u64(msg::BYTES, data.len() as u64).finish(), &[]);
                                }
                                Some(Err(e)) => {
                                    let _ = rt::send(ch, &Writer::new(msg::FILE_END).u32(msg::REQ, req).str(msg::ERROR, &alloc::format!("{e:?}")).finish(), &[]);
                                }
                                None => {
                                    let _ = rt::send(ch, &Writer::new(msg::FILE_END).u32(msg::REQ, req).str(msg::ERROR, &alloc::format!("there's no {path} on the stick")).finish(), &[]);
                                }
                            }
                        }
                        msg::EXPORT_END if Some(which) == export_at => {
                            println!("mediad: exported {written} files to {serial:?}{}", failed.as_ref().map(|e| alloc::format!(" (stopped: {e})")).unwrap_or_default());
                            let mut w = Writer::new(msg::EXPORT_DONE).u32(msg::REQ, req).u64(msg::DONE, written);
                            if let Some(e) = failed.take() {
                                w = w.str(msg::ERROR, &e);
                            }
                            let _ = rt::send(channels[which], &w.finish(), &[]);
                            written = 0;
                        }
                        _ => {}
                    }
                }
                Err(Error::ShouldWait) => break,
                Err(_) => return,
            }
        }
    }
}

/// An unreadable USB stick: wait until it's pulled out before taking the next.
fn wait_for_removal(usb_events: Option<Handle>) {
    let Some(ch) = usb_events else { return };
    while let Ok((data, _)) = rt::recv(ch) {
        if Reader::new(&data).is_some_and(|r| r.kind == usb::DETACHED) {
            return;
        }
    }
}

fn import(
    vol: &mut Volume<MediaDisk>,
    files: &[&fat::Entry],
    vault: &mut VaultClient,
    events: Handle,
    req: u32,
    cause: &str,
    serial: &str,
) {
    let t0 = rt::now_us();
    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    let mut done = 0usize;
    let mut stored_bytes = 0u64;
    // First pass: digests, so byte-identical copies can be marked (the
    // earliest-modified copy is the original; same rule as the simulator).
    let mut dedupe = media::Dedupe::default();
    for e in files {
        if (e.size as usize) <= MAX_CONTENT {
            let c = vol.read(e, MAX_CONTENT).unwrap_or_default();
            dedupe.see(&media::digest(&c), &e.modified_iso().unwrap_or_default(), &e.path);
        }
    }
    for chunk in files.chunks(BATCH) {
        let mut batch: Vec<(&str, Vec<(String, String)>, Vec<u8>)> = Vec::with_capacity(chunk.len());
        for e in chunk {
            let content = if (e.size as usize) <= MAX_CONTENT { vol.read(e, MAX_CONTENT).unwrap_or_default() } else { Vec::new() };
            let info = media::FileInfo { name: &e.name, path: &e.path, size: e.size as u64, modified: e.modified_iso() };
            // v2 heuristics (docs/spikes/semantic-import.md: +5 benchmark tasks, no model).
            let (ty, mut props) = media::tolerant::classify(&info, &content);
            if let Some(orig) = media::prop(&props, "digest").and_then(|d| dedupe.original_of(d, &e.path)) {
                props.push((String::from("duplicate_of"), String::from(orig)));
            }
            props.push((String::from("source"), alloc::format!("media:{serial}")));
            match counts.iter_mut().find(|(t, _)| *t == ty) {
                Some((_, n)) => *n += 1,
                None => counts.push((ty, 1)),
            }
            stored_bytes += content.len() as u64;
            batch.push((ty, props, content));
        }
        if let Err(e) = vault.put_many(&batch, "import", cause) {
            println!("mediad: import failed: {e}");
            let m = Writer::new(msg::IMPORTED).u32(msg::REQ, req).str(msg::ERROR, &e).finish();
            let _ = rt::send(events, &m, &[]);
            return;
        }
        done += chunk.len();
        let m = Writer::new(msg::PROGRESS).u32(msg::REQ, req).u64(msg::DONE, done as u64).u64(msg::FILES, files.len() as u64).finish();
        let _ = rt::send(events, &m, &[]);
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    let summary: Vec<String> = counts.iter().map(|(t, n)| alloc::format!("{n} {}", media::plural(t, *n))).collect();
    let summary = summary.join(", ");
    println!(
        "mediad: imported {done} files ({} KiB) in {} ms: {summary}",
        stored_bytes / 1024,
        (rt::now_us() - t0) / 1000
    );
    let m = Writer::new(msg::IMPORTED)
        .u32(msg::REQ, req)
        .u64(msg::DONE, done as u64)
        .u64(msg::BYTES, stored_bytes)
        .str(msg::CAUSE, cause)
        .str(msg::SUMMARY, &summary)
        .finish();
    let _ = rt::send(events, &m, &[]);
}
