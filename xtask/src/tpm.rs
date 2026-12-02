//! `cargo xtask tpmcheck`: lib/tpm against swtpm (a software TPM, a dev
//! tool) over TCP, before it runs inside Atrium.

use crate::root;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use tpm::{Error, Tpm, Transport};

struct Tcp(TcpStream);

impl Transport for Tcp {
    fn exchange(&mut self, cmd: &[u8]) -> Result<Vec<u8>, Error> {
        self.0.write_all(cmd).map_err(|_| Error::Io)?;
        let mut head = [0u8; 10];
        self.0.read_exact(&mut head).map_err(|_| Error::Io)?;
        let size = u32::from_be_bytes(head[2..6].try_into().unwrap()) as usize;
        let mut rest = vec![0u8; size.saturating_sub(10)];
        self.0.read_exact(&mut rest).map_err(|_| Error::Io)?;
        let mut out = head.to_vec();
        out.extend(rest);
        Ok(out)
    }
}

fn swtpm(state: &str, port: u16) -> Result<(Child, Tpm<Tcp>), String> {
    let dir = root().join("target").join(state);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let child = Command::new("swtpm")
        .args(["socket", "--tpm2", "--flags", "not-need-init"])
        .arg("--tpmstate")
        .arg(format!("dir={}", dir.display()))
        .args(["--server", &format!("type=tcp,port={port}"), "--ctrl", &format!("type=tcp,port={}", port + 1)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("swtpm: {e}"))?;
    for _ in 0..50 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            let mut t = Tpm::new(Tcp(s));
            t.startup().map_err(|e| format!("startup: {e:?}"))?;
            return Ok((child, t));
        }
        sleep(Duration::from_millis(100));
    }
    Err("swtpm didn't start".into())
}

fn sha256(b: &[u8]) -> [u8; 32] {
    let out = Command::new("sha256sum").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().and_then(|mut c| {
        c.stdin.take().unwrap().write_all(b)?;
        c.wait_with_output()
    });
    let hex = String::from_utf8(out.unwrap().stdout).unwrap();
    let mut d = [0u8; 32];
    for i in 0..32 {
        d[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    d
}

pub fn check() -> Result<(), String> {
    let _ = fs::remove_dir_all(root().join("target/tpmcheck-a"));
    let _ = fs::remove_dir_all(root().join("target/tpmcheck-b"));
    let (mut a, mut t) = swtpm("tpmcheck-a", 2321)?;
    let result = (|| -> Result<(), String> {
        let pcrs = [0u8, 2, 4, 7];
        t.pcr_extend(7, &[7; 32]).map_err(|e| format!("extend: {e:?}"))?;
        let vals = t.pcr_read(&pcrs).map_err(|e| format!("pcr_read: {e:?}"))?;
        println!("PCRs 0,2,4,7 read ({} values; PCR 7 = {:02x?}…)", vals.len(), &vals[3][..4]);
        let policy = t.pcr_password_policy(&pcrs).map_err(|e| format!("policy: {e:?}"))?;
        let expected = tpm::expected_policy(&vals, &pcrs, sha256);
        if policy != expected {
            return Err(format!("policy digest {policy:02x?} != expected {expected:02x?}"));
        }
        println!("policy digest from the TPM matches the spec's formula");
        let secret = [0xA5u8; 32];
        let sealed = t.seal_to_pcrs(&secret, b"correct horse", &pcrs).map_err(|e| format!("seal: {e:?}"))?;
        println!("sealed: {} bytes public, {} bytes private", sealed.public.len(), sealed.private.len());
        let back = t.unseal_with_pcrs(&sealed, b"correct horse", &pcrs).map_err(|e| format!("unseal: {e:?}"))?;
        if back != secret {
            return Err("unsealed something else".into());
        }
        println!("unsealed with the right passphrase and PCRs");
        match t.unseal_with_pcrs(&sealed, b"wrong horse", &pcrs) {
            Err(e) if e.is_auth_fail() => println!("wrong passphrase: refused by the TPM (auth fail, counted)"),
            other => return Err(format!("wrong passphrase gave {other:?}")),
        }
        t.pcr_extend(4, &[4; 32]).map_err(|e| format!("extend: {e:?}"))?;
        match t.unseal_with_pcrs(&sealed, b"correct horse", &pcrs) {
            Err(e) if e.is_policy_fail() => println!("PCR 4 changed (a different boot loader): refused (policy fail)"),
            other => return Err(format!("changed PCR gave {other:?}")),
        }
        Ok(())
    })();
    let _ = a.kill();
    let _ = a.wait();
    result?;
    // The same blob on another TPM doesn't even load.
    let (mut b, mut t2) = swtpm("tpmcheck-b", 2331)?;
    let r = (|| -> Result<(), String> {
        let pcrs = [0u8, 2, 4, 7];
        let sealed = {
            let (mut c, mut t3) = swtpm("tpmcheck-a", 2341)?;
            let s = t3.seal_to_pcrs(&[1; 32], b"x", &pcrs).map_err(|e| format!("{e:?}"));
            let _ = c.kill();
            let _ = c.wait();
            s?
        };
        match t2.unseal_with_pcrs(&sealed, b"x", &pcrs) {
            Err(e) => println!("on another TPM: refused ({e:?})"),
            Ok(_) => return Err("another TPM unsealed it".into()),
        }
        Ok(())
    })();
    let _ = b.kill();
    let _ = b.wait();
    r
}

/// Boots the A/B system disk with the TPM; returns the serial log.
fn boot(steps: &[&str], fresh_tpm: bool) -> Result<String, String> {
    let mut a: Vec<String> = ["--system", "--tpm", "--mock", "--encrypt", "--show-recovery", "--timeout", "120"].iter().map(|s| s.to_string()).collect();
    if fresh_tpm {
        a.push("--fresh-tpm".into());
    }
    a.extend(steps.iter().map(|s| s.to_string()));
    crate::run(&a)?;
    Ok(fs::read_to_string(root().join("target/run/serial.log")).unwrap_or_default())
}

fn expect(log: &str, what: &str) -> Result<(), String> {
    if log.contains(what) { Ok(()) } else { Err(format!("expected {what:?} in the system log")) }
}

/// Replaces Ignition on the system disk's ESP with a build that differs
/// only by a tag: the same signing key, a different binary (so PCR 4).
fn swap_ignition() -> Result<(), String> {
    let dir = root().join("target/variant");
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .current_dir(root())
        .args(["build", "--release", "-p", "ignition", "--target", "x86_64-unknown-uefi"])
        .env("CARGO_TARGET_DIR", &dir)
        .env("ATRIUM_IGNITION_TAG", "swapped")
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("building the other Ignition failed".into());
    }
    let efi = dir.join("x86_64-unknown-uefi/release/ignition.efi");
    let img = format!("{}@@{}", crate::ab::disk_path().display(), 2048 * 512);
    let out = Command::new("mcopy").env("MTOOLS_SKIP_CHECK", "1").args(["-o", "-i", &img]).arg(&efi).arg("::/EFI/BOOT/BOOTX64.EFI").output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("mcopy: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

fn recovery_key(log: &str) -> Option<String> {
    let at = log.find("[dev] recovery key ")? + "[dev] recovery key ".len();
    Some(log[at..at + 39].to_string())
}

/// `cargo xtask tpmtest`: a Vault sealed to the TPM, across reboots, a
/// wrong passphrase, a swapped boot loader, and another machine's TPM.
pub fn tpmtest() -> Result<(), String> {
    let mut report = Vec::new();
    let mut note = |s: &str| {
        println!("== {s}");
        report.push(s.to_string());
    };
    let a = crate::ab::system_image("2026.12-tpm", &[])?;
    crate::ab::new_disk(&a, None, sysimage::bcb::Bcb::fresh())?;
    let pass = "Sealed Vault 1";
    // 1. A new Vault, sealed; its recovery key shown once.
    let log = boot(&["--expect", "choose a passphrase", "--keys", pass, "--key", "ret", "--expect", "type the passphrase again", "--keys", pass, "--key", "ret", "--expect", "recovery key is shown once", "--key", "ret", "--expect", "conductor: ready", "--type", "/do create note set title=\"Sealed\" content \"behind the TPM\"", "--expect", "bench: result"], true)?;
    expect(&log, "measured the image into PCR 9")?;
    expect(&log, "sealed to this machine's TPM (PCRs 0, 2, 4, 7)")?;
    let recovery = recovery_key(&log).ok_or("no recovery key in the dev log")?;
    note("new Vault: key sealed to PCRs 0, 2, 4, 7 with the passphrase as the TPM object's authorization; recovery key shown once");
    // 2. The same machine: the passphrase unlocks; a wrong one is counted.
    let log = boot(&["--expect", "waiting for the passphrase", "--keys", "Wrong Vault 1", "--key", "ret", "--expect", "wrong passphrase (the TPM counts", "--keys", pass, "--key", "ret", "--expect", "the Vault is unlocked", "--type", "/do note where title ~ Sealed | count", "--expect", "bench: result view n=1"], false)?;
    expect(&log, "the TPM released its key")?;
    note("reboot: a wrong passphrase is refused by the TPM (and counted), the right one unseals; the note is there");
    // 3. A different boot loader: the TPM refuses; the recovery key opens
    //    the Vault and the key is sealed again to the new startup.
    swap_ignition()?;
    let pass2 = "Sealed Vault 2";
    let log = boot(&["--expect", "(swapped)", "--expect", "waiting for the passphrase", "--keys", pass, "--key", "ret", "--expect", "needs its recovery key", "--keys", &recovery, "--key", "ret", "--keys", pass2, "--key", "ret", "--keys", pass2, "--key", "ret", "--expect", "sealed again to this startup", "--type", "/do note where title ~ Sealed | count", "--expect", "bench: result view n=1"], false)?;
    expect(&log, "this machine's startup has changed since the Vault was sealed")?;
    note("boot loader swapped (same signing key, different binary, so PCR 4 changed): the TPM refuses even the right passphrase; the recovery key opens the Vault, which is sealed again under a new passphrase");
    let log = boot(&["--expect", "waiting for the passphrase", "--keys", pass2, "--key", "ret", "--expect", "the Vault is unlocked"], false)?;
    expect(&log, "the TPM released its key")?;
    note("next boot with that boot loader: the new passphrase alone unlocks");
    // 4. Another machine's TPM: the sealed key doesn't even load there.
    let log = boot(&["--expect", "waiting for the passphrase", "--keys", pass2, "--key", "ret", "--expect", "needs its recovery key"], true)?;
    expect(&log, "the TPM won't release the Vault's key here")?;
    note("the disk in another machine (a fresh TPM): refused; only the recovery key would open it");
    // 5. Nothing readable on the disk.
    let disk = fs::read(crate::ab::disk_path()).map_err(|e| e.to_string())?;
    for needle in [&b"behind the TPM"[..], pass.as_bytes(), pass2.as_bytes(), recovery.as_bytes()] {
        if disk.windows(needle.len()).any(|w| w == needle) {
            return Err(format!("{:?} is on the disk in plaintext", String::from_utf8_lossy(needle)));
        }
    }
    note("the disk holds neither the note, the passphrases nor the recovery key in plaintext");
    println!("\nTPM test:");
    for r in &report {
        println!("  - {r}");
    }
    Ok(())
}
