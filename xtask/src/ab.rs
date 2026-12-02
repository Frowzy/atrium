//! A/B system disks for QEMU: a GPT disk with the ESP (Ignition only),
//! the boot control block, two slots for signed system images, and the
//! Vault; and the test that updates and rolls back across reboots.

use crate::{SERVERS, root, run};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use sysimage::bcb::Bcb;
use sysimage::{gpt, image};

pub const DISK_SECTORS: u64 = 256 * 2048; // 256 MiB
const ESP_SECTORS: u64 = 32 * 2048;
const SLOT_SECTORS: u64 = 32 * 2048;

pub fn disk_path() -> PathBuf {
    root().join("target/system.img")
}

fn seed() -> Result<[u8; 32], String> {
    let p = root().join("target/keys/dev-signing.seed");
    fs::read(&p).map_err(|e| format!("{}: {e} (built by Ignition's build script)", p.display()))?.try_into().map_err(|_| "the dev seed isn't 32 bytes".into())
}

/// A signed image of the current build; `omit` leaves servers out of the
/// bundle (a deliberately broken system that never confirms its boot).
pub fn system_image(version: &str, omit: &[&str]) -> Result<Vec<u8>, String> {
    let target = root().join("target");
    let kernel = fs::read(target.join("esp/atrium/keel.elf")).map_err(|e| format!("keel.elf: {e}"))?;
    let servers: Vec<&str> = SERVERS.iter().copied().filter(|s| !omit.contains(s)).collect();
    let bundle = crate::make_bundle_of(&target, &servers)?;
    Ok(image::build(&kernel, &bundle, version, &seed()?))
}

fn layout() -> Vec<gpt::NewPartition<'static>> {
    vec![
        gpt::NewPartition { name: "EFI system", type_guid: gpt::TYPE_ESP, sectors: ESP_SECTORS },
        gpt::NewPartition { name: "atrium-boot", type_guid: gpt::TYPE_ATRIUM_BOOT, sectors: 2048 },
        gpt::NewPartition { name: "atrium-a", type_guid: gpt::TYPE_ATRIUM_SYSTEM, sectors: SLOT_SECTORS },
        gpt::NewPartition { name: "atrium-b", type_guid: gpt::TYPE_ATRIUM_SYSTEM, sectors: SLOT_SECTORS },
        gpt::NewPartition { name: "atrium-vault", type_guid: gpt::TYPE_ATRIUM_VAULT, sectors: 0 },
    ]
}

/// First LBAs of: ESP, boot, A, B, vault.
fn firsts() -> Vec<u64> {
    gpt::build(DISK_SECTORS, &layout(), [0; 16]).2
}

/// A FAT16 ESP holding only Ignition, made by mkfs.fat and mtools.
fn esp() -> Result<Vec<u8>, String> {
    let tmp = root().join("target/esp-part.img");
    let _ = fs::remove_file(&tmp);
    let run = |c: &mut Command, what: &str| -> Result<(), String> {
        let out = c.env("MTOOLS_SKIP_CHECK", "1").output().map_err(|e| format!("{what}: {e}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("{what}: {}", String::from_utf8_lossy(&out.stderr))) }
    };
    run(Command::new("mkfs.fat").args(["-C", "-F", "16", "-n", "ATRIUM-ESP"]).arg(&tmp).arg((ESP_SECTORS / 2).to_string()), "mkfs.fat")?;
    run(Command::new("mmd").arg("-i").arg(&tmp).args(["::/EFI", "::/EFI/BOOT"]), "mmd")?;
    let efi = root().join("target/esp/EFI/BOOT/BOOTX64.EFI");
    run(Command::new("mcopy").arg("-i").arg(&tmp).arg(&efi).arg("::/EFI/BOOT/BOOTX64.EFI"), "mcopy")?;
    fs::read(&tmp).map_err(|e| e.to_string())
}

fn write_at(path: &Path, lba: u64, data: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new().write(true).open(path).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(lba * 512)).map_err(|e| e.to_string())?;
    f.write_all(data).map_err(|e| e.to_string())
}

/// A new disk: GPT, ESP, a fresh boot control block, slot A (and B).
pub fn new_disk(a: &[u8], b: Option<&[u8]>, bcb: Bcb) -> Result<(), String> {
    let path = disk_path();
    let f = fs::File::create(&path).map_err(|e| e.to_string())?;
    f.set_len(DISK_SECTORS * 512).map_err(|e| e.to_string())?;
    drop(f);
    let (start, end, first) = gpt::build(DISK_SECTORS, &layout(), *b"ATRIUM-SYSDISK01");
    write_at(&path, 0, &start)?;
    write_at(&path, DISK_SECTORS - end.len() as u64 / 512, &end)?;
    write_at(&path, first[0], &esp()?)?;
    write_at(&path, first[1], &bcb.encode())?;
    write_at(&path, first[2], a)?;
    if let Some(b) = b {
        write_at(&path, first[3], b)?;
    }
    Ok(())
}

/// Writes an image into a slot of the existing disk (as an installer would).
pub fn write_slot(slot: u8, img: &[u8]) -> Result<(), String> {
    let f = firsts();
    let mut padded = img.to_vec();
    padded.resize(padded.len().div_ceil(512) * 512 + 512, 0); // and clear what follows
    write_at(&disk_path(), f[2 + slot as usize], &padded)
}

pub fn read_bcb() -> Result<Bcb, String> {
    let data = fs::read(disk_path()).map_err(|e| e.to_string())?;
    let at = (firsts()[1] * 512) as usize;
    Bcb::decode(&data[at..at + 512]).ok_or("the boot control block is damaged".into())
}

pub fn write_bcb(b: &Bcb) -> Result<(), String> {
    write_at(&disk_path(), firsts()[1], &b.encode())
}

/// `cargo xtask disk [--b]`: a new system disk with the current build in A
/// (and in B with --b).
pub fn disk_command(args: &[String]) -> Result<(), String> {
    let a = system_image("dev-A", &[])?;
    let b = if args.iter().any(|x| x == "--b") { Some(system_image("dev-B", &[])?) } else { None };
    new_disk(&a, b.as_deref(), Bcb::fresh())?;
    println!("{}: GPT (ESP, atrium-boot, atrium-a, atrium-b, atrium-vault); slot A {} KiB, signed", disk_path().display(), a.len() / 1024);
    Ok(())
}

fn serial() -> String {
    fs::read_to_string(root().join("target/run/serial.log")).unwrap_or_default()
}

/// One boot; returns the serial log. `steps` are xtask run steps.
fn boot(nvme: bool, steps: &[&str]) -> Result<String, String> {
    let mut a: Vec<String> = vec!["--system".into(), "--mock".into(), "--timeout".into(), "90".into()];
    if nvme {
        a.push("--nvme".into());
    }
    a.extend(steps.iter().map(|s| s.to_string()));
    run(&a)?;
    Ok(serial())
}

fn expect(log: &str, what: &str) -> Result<(), String> {
    if log.contains(what) { Ok(()) } else { Err(format!("expected {what:?} in the system log")) }
}

/// `cargo xtask abtest`: install, confirm, fail, roll back, tamper.
pub fn abtest(args: &[String]) -> Result<(), String> {
    let nvme = args.iter().any(|a| a == "--nvme");
    let mut report = Vec::new();
    let mut note = |s: String| {
        println!("== {s}");
        report.push(s);
    };

    // 1. A fresh disk boots A, and the Vault (its own partition) works.
    new_disk(&system_image("2026.12-1", &[])?, None, Bcb::fresh())?;
    let log = boot(nvme, &["--expect", "boot confirmed", "--expect", "conductor: ready", "--type", "/do create note set title=\"Kept across updates\" content \"in the Vault partition\"", "--expect", "bench: result"])?;
    expect(&log, "slot A: known good")?;
    expect(&log, "the Vault is the \"atrium-vault\" partition")?;
    note(format!("fresh disk: slot A boots (2026.12-1), Vault in its partition; {:?}", read_bcb()?));

    // 2. An update in B is tried, comes up, and is confirmed.
    write_slot(1, &system_image("2026.12-2", &[])?)?;
    write_bcb(&read_bcb()?.install(1))?;
    let log = boot(nvme, &["--expect", "boot confirmed"])?;
    expect(&log, "slot B: on trial (tries left 2")?;
    expect(&log, "image 2026.12-2")?;
    expect(&log, "slot B confirmed good")?;
    let b = read_bcb()?;
    if b.active != 1 || !b.good[1] {
        return Err(format!("B should be active and good: {b:?}"));
    }
    let log = boot(nvme, &["--expect", "boot confirmed"])?;
    expect(&log, "slot B: known good")?;
    note(format!("update to B (2026.12-2): on trial, confirmed by the running system, then known good; {b:?}"));

    // 3. A broken update in A (no broker: nothing confirms it) gets three
    //    tries, then B comes back by itself.
    write_slot(0, &system_image("2026.12-3-broken", &["warden"])?)?;
    write_bcb(&read_bcb()?.install(0))?;
    for left in (0..3).rev() {
        let log = boot(nvme, &["--expect", "conductor: ready"])?;
        expect(&log, &format!("slot A: on trial (tries left {left}"))?;
        expect(&log, "image 2026.12-3-broken")?;
        if log.contains("boot confirmed") {
            return Err("the broken image confirmed its boot".into());
        }
    }
    let log = boot(nvme, &["--expect", "boot confirmed"])?;
    expect(&log, "slot B: known good")?;
    expect(&log, "image 2026.12-2")?;
    note(format!("broken update to A (no broker): 3 unconfirmed boots, then B (2026.12-2) again by itself; {:?}", read_bcb()?));

    // 4. A tampered update is refused before it runs, in the same power-on.
    let mut bad = system_image("2026.12-4", &[])?;
    let n = bad.len();
    bad[n / 2] ^= 0x01;
    write_slot(0, &bad)?;
    write_bcb(&read_bcb()?.install(0))?;
    let log = boot(nvme, &["--expect", "boot confirmed"])?;
    expect(&log, "the image's contents don't match its signed hash; abandoning it")?;
    expect(&log, "slot B: known good")?;
    note("tampered update to A (one bit flipped): hash check fails, A abandoned, B boots in the same power-on".into());

    // 5. Signed with another key: refused the same way.
    let other = image::build(b"not keel", b"not a bundle", "evil", &[0x5A; 32]);
    write_slot(0, &other)?;
    write_bcb(&read_bcb()?.install(0))?;
    let log = boot(nvme, &["--expect", "boot confirmed", "--expect", "conductor: ready", "--type", "/do note where title ~ \"Kept across updates\" | count", "--expect", "bench: result view n=1"])?;
    expect(&log, "the image's signature doesn't verify; abandoning it")?;
    note("image signed with another key: signature check fails, B boots; the note from step 1 is still in the Vault".into());

    // 6. The person installs an update from a USB stick: verified by the
    //    broker, approved with the chord, written to the other slot, restart.
    let log = boot(nvme, &["--media", "--update-on-stick", "2026.12-6", "--expect", "boot confirmed", "--expect", "holds an Atrium update", "--type", "install update", "--expect", "signature and hash verified", "--chord", "--expect", "restarting", "--expect-exit"])?;
    expect(&log, "wrote ")?;
    let log = boot(nvme, &["--expect", "boot confirmed"])?;
    expect(&log, "image 2026.12-6")?;
    expect(&log, "on trial (tries left 2")?;
    expect(&log, "confirmed good")?;
    note(format!("update from a USB stick (2026.12-6): verified, approved with the chord, written to the free slot, restarted into, confirmed; {:?}", read_bcb()?));

    // 7. An update signed with another key is refused before anything is written.
    let before = read_bcb()?;
    let log = boot(nvme, &["--media", "--update-on-stick", "evil", "--expect", "boot confirmed", "--expect", "holds an Atrium update", "--type", "install update", "--expect", "bench: result update refused"])?;
    if log.contains("waiting for the chord") || read_bcb()?.active != before.active {
        return Err("an update signed with another key got through".into());
    }
    note("update signed with another key, from a USB stick: refused before anything was written".into());

    println!("\nA/B test ({}):", if nvme { "system disk on NVMe" } else { "system disk on virtio-blk" });
    for r in &report {
        println!("  - {r}");
    }
    Ok(())
}
