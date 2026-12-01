//! mediad: removable media (a USB-stick stand-in in M1). Reads the FAT volume
//! on a virtio disk and imports its files into the Vault as typed objects.
//! Foreign filesystems are parsed here, in their own process, never in vaultd.
#![no_std]
#![no_main]

extern crate alloc;


use alloc::string::String;
use alloc::vec::Vec;
use fat::{Disk, Volume};
use rt::proto::{Reader, Writer, media as msg};
use rt::vault::VaultClient;
use rt::{Bootstrap, Error, Handle, println};
use virtio::blk::Blk;

rt::entry!(main);

/// Largest file content stored in M1 (bigger files keep metadata only).
const MAX_CONTENT: usize = 2 << 20;
const BATCH: usize = 32;

struct BlkDisk(Blk);

impl Disk for BlkDisk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), fat::Error> {
        self.0.read(sector, buf).map_err(|_| fat::Error::Io)
    }
}

impl fat::DiskMut for BlkDisk {
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), fat::Error> {
        self.0.write(sector, buf).map_err(|_| fat::Error::Io)
    }
    fn flush(&mut self) -> Result<(), fat::Error> {
        self.0.flush().map_err(|_| fat::Error::Io)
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
    let dev = boot.take("device").expect("no media device");
    let events = boot.take("events").expect("no events channel");
    let mut vault = VaultClient::new(boot.take("vault").expect("no vault channel"));
    // The broker's channel: approved exports only (it holds the Seal).
    let export = boot.take("export");

    let mut blk = match Blk::open(dev) {
        Ok(b) => b,
        Err(e) => {
            println!("mediad: device setup failed: {e:?}");
            return;
        }
    };
    let serial = blk.id();
    let mut vol = match Volume::open(BlkDisk(blk)) {
        Ok(v) => v,
        Err(e) => {
            println!("mediad: {serial:?} has no readable FAT volume: {e:?}");
            let m = Writer::new(msg::MEDIUM).str(msg::SERIAL, &serial).str(msg::ERROR, "unreadable medium").finish();
            let _ = rt::send(events, &m, &[]);
            return;
        }
    };
    let entries = match vol.walk() {
        Ok(e) => e,
        Err(e) => {
            println!("mediad: cannot list {serial:?}: {e:?}");
            return;
        }
    };
    let files: Vec<&fat::Entry> = entries.iter().filter(|e| !e.is_dir).collect();
    let bytes: u64 = files.iter().map(|e| e.size as u64).sum();
    let label = if vol.label.is_empty() || vol.label == "NO NAME" { serial.clone() } else { vol.label.clone() };
    println!("mediad: medium {serial:?} ({:?}, label {label:?}): {} files, {} KiB", vol.fat_type(), files.len(), bytes / 1024);
    let m = Writer::new(msg::MEDIUM)
        .str(msg::SERIAL, &serial)
        .str(msg::LABEL, &label)
        .u64(msg::FILES, files.len() as u64)
        .u64(msg::BYTES, bytes)
        .finish();
    let _ = rt::send(events, &m, &[]);

    let channels: Vec<Handle> = core::iter::once(events).chain(export).collect();
    let (mut written, mut failed): (u64, Option<String>) = (0, None);
    loop {
        let Ok(which) = rt::wait(&channels, None) else { return };
        loop {
            match rt::try_recv(channels[which]) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    let req = r.u32(msg::REQ).unwrap_or(0);
                    match r.kind {
                        msg::IMPORT if which == 0 => {
                            let cause = r.string(msg::CAUSE);
                            import(&mut vol, &files, &mut vault, events, req, &cause, &serial);
                        }
                        msg::EXPORT_FILE if which == 1 => {
                            if failed.is_none() {
                                match vol.create(&r.string(msg::PATH), r.get(msg::CONTENT).unwrap_or(&[]), stamp(&r.string(msg::MODIFIED))) {
                                    Ok(_) => written += 1,
                                    Err(e) => failed = Some(alloc::format!("{e:?}")),
                                }
                            }
                        }
                        msg::EXPORT_END if which == 1 => {
                            println!("mediad: exported {written} files to {serial:?}{}", failed.as_ref().map(|e| alloc::format!(" (stopped: {e})")).unwrap_or_default());
                            let mut w = Writer::new(msg::EXPORT_DONE).u32(msg::REQ, req).u64(msg::DONE, written);
                            if let Some(e) = failed.take() {
                                w = w.str(msg::ERROR, &e);
                            }
                            let _ = rt::send(channels[1], &w.finish(), &[]);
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

fn import(
    vol: &mut Volume<BlkDisk>,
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
