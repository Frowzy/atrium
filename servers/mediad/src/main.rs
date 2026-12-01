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

fn main(mut boot: Bootstrap) {
    let dev = boot.take("device").expect("no media device");
    let events = boot.take("events").expect("no events channel");
    let mut vault = VaultClient::new(boot.take("vault").expect("no vault channel"));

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

    loop {
        if rt::wait(&[events], None).is_err() {
            return;
        }
        loop {
            match rt::try_recv(events) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    if r.kind == msg::IMPORT {
                        let req = r.u32(msg::REQ).unwrap_or(0);
                        let cause = r.string(msg::CAUSE);
                        import(&mut vol, &files, &mut vault, events, req, &cause, &serial);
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
