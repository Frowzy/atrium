//! Atrium dev tool (host only, never ships).
//!
//!   cargo xtask build                 build Ignition + Keel (+ bundle) into target/esp
//!   cargo xtask run [options]         build, boot in QEMU, watch the serial log
//!   cargo xtask test                  run host unit tests for the libraries
//!   cargo xtask provenance            fail if any non-workspace crate is in Cargo.lock
//!   cargo xtask sim [PROGRAM]...      run the shell on Linux, no QEMU (see sim.rs)
//!   cargo xtask bench [options]       run the benchmark (see bench.rs, bench/README.md)
//!   cargo xtask disk [--b CURRENT] build target/system.img: GPT, ESP, signed slot A (and B)
//!   cargo xtask abtest [--nvme]       updates and rollbacks across reboots on that disk
//!   cargo xtask tpmcheck              lib/tpm against swtpm on the host
//!   cargo xtask tpmtest               a TPM-sealed Vault: reboots, wrong passphrase, swapped boot loader, another TPM
//!   cargo xtask powercut [--nvme] [--rounds N]
//!                                     crash QEMU mid-import N times; the Vault must recover
//!
//! run options:
//!   --expect TEXT     wait for TEXT on the serial log (repeatable, in order)
//!   --timeout SECS    give up after SECS (default 90)
//!   --screenshot PATH save a PNG of the screen once all expectations are met
//!   --type TEXT       type TEXT (then Enter) after the expectations are met
//!   --chord           press the consent chord (Ctrl+Alt+Enter)
//!   --key NAME        press one key (QEMU qcode: tab, esc, …)
//!   --keys TEXT       type TEXT without pressing Enter
//!   --after TEXT      wait for TEXT after typing (repeatable)
//!   --cut MS          wait MS milliseconds, then kill QEMU outright (a crash); ends the run
//!   --expect-exit     wait for QEMU to exit by itself (the guest switched off); ends the run
//!   --interactive     keep running until QEMU exits (no expectations)
//!   --mock            serve a local mock of the Messages API and point Atrium at it
//!   --fresh-vault     start with an empty Vault disk (it persists across runs otherwise)
//!   --nvme            the Vault disk is an NVMe controller (else virtio-blk)
//!   --system          boot from target/system.img (A/B slots, Vault partition; `cargo xtask disk`)
//!   --update-on-stick V   with --media: a signed system image V on the stick ("evil": another key)
//!   --tpm, --fresh-tpm    a TPM 2.0 (swtpm), state kept in target/run/tpm (or started afresh)
//!   --show-recovery   dev only: print a new Vault's recovery key in the log (for tests)
//!   --usb             keyboard and stick on an xHCI controller (USB) instead of virtio
//!   --keyboard ps2    type on the machine's PS/2 keyboard (q35's i8042), the only keyboard
//!   --hub             with --usb: the keyboard behind a hub (port 1.1) and the stick
//!                     behind a second hub on that one (port 1.3.1)
//!   --nic MODEL       the network card: virtio (default) or igb (Intel 82576)
//!   --lid open|closed add a test lid device to the ACPI tables (xtask/acpi/lid.asl, via iasl)
//!   --stick-later     with --usb --media: the stick isn't plugged in at boot
//!   --plug-stick, --unplug-stick, --qmp JSON
//!                     steps: hot-plug the USB stick, or send any QMP command
//!   --encrypt         a fresh Vault disk is encrypted (the passphrase is typed at boot)
//!   --media           attach a writable FAT16 stick image holding the 500-file test corpus
//!                     (rebuilt each run with mkfs.fat and mcopy; exports land on it)
//!   --smp N, --mem SIZE, --net, --ca-file PATH
//!   --api-key-file PATH | --api-key-env VAR   pass a Claude API key via fw_cfg (dev only)

mod ab;
mod bench;
mod corpus;
mod enrich;
mod screen;
mod sim;
mod tpm;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const OVMF_CODE: &str = "/usr/share/OVMF/OVMF_CODE_4M.fd";
const OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";
const FAILURE_MARKERS: [&str; 3] = ["[keel] PANIC", "[keel] FATAL", "[ignition] fatal"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn cargo() -> Command {
    let mut c = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.current_dir(root());
    c
}

fn run_ok(mut cmd: Command, what: &str) -> Result<(), String> {
    let status = cmd.status().map_err(|e| format!("{what}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what} failed ({status})")) }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build") => build().map(|_| ()),
        Some("run") => build().and_then(|_| run(&args[1..])),
        Some("test") => test(),
        Some("provenance") => provenance(),
        Some("sim") => sim::main(&args[1..]),
        Some("bench") => bench::main(&args[1..]),
        Some("powercut") => build().and_then(|_| powercut(&args[1..])),
        Some("disk") => build().and_then(|_| ab::disk_command(&args[1..])),
        Some("abtest") => build().and_then(|_| ab::abtest(&args[1..])),
        Some("tpmcheck") => tpm::check(),
        Some("tpmtest") => build().and_then(|_| tpm::tpmtest()),
        _ => {
            eprintln!("usage: cargo xtask <build|run|test|provenance|sim|bench|powercut> [options]");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Server binaries packed into the boot bundle, in start order.
const SERVERS: &[&str] = &["glass", "inputd", "netd", "vaultd", "warden", "usbd", "mediad", "conductor", "weftrun"];

pub fn build() -> Result<PathBuf, String> {
    provenance()?;
    let mut c = cargo();
    c.args(["build", "--release", "-p", "ignition", "--target", "x86_64-unknown-uefi"]);
    run_ok(c, "building ignition")?;
    let mut c = cargo();
    c.args(["build", "--release", "-p", "keel", "--target", "x86_64-unknown-none"]);
    run_ok(c, "building keel")?;
    for server in SERVERS {
        let mut c = cargo();
        c.args(["build", "--release", "-p", server, "--target", "x86_64-unknown-none"]);
        run_ok(c, &format!("building {server}"))?;
    }

    let target = root().join("target");
    let esp = target.join("esp");
    fs::create_dir_all(esp.join("EFI/BOOT")).map_err(|e| e.to_string())?;
    fs::create_dir_all(esp.join("atrium")).map_err(|e| e.to_string())?;
    copy(&target.join("x86_64-unknown-uefi/release/ignition.efi"), &esp.join("EFI/BOOT/BOOTX64.EFI"))?;
    strip_copy(&target.join("x86_64-unknown-none/release/keel"), &esp.join("atrium/keel.elf"))?;
    if !SERVERS.is_empty() {
        let bundle = make_bundle(&target)?;
        fs::write(esp.join("atrium/bundle.bin"), bundle).map_err(|e| e.to_string())?;
    }
    Ok(esp)
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    fs::copy(from, to).map(|_| ()).map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))
}

/// Copies an ELF without debug info (keeps symbols for backtraces).
fn strip_copy(from: &Path, to: &Path) -> Result<(), String> {
    let status = Command::new("llvm-objcopy").arg("--strip-debug").arg(from).arg(to).status();
    match status {
        Ok(s) if s.success() => Ok(()),
        _ => copy(from, to),
    }
}

/// Boot bundle format (little endian):
///   magic "ATRBUNDL", u32 count, then per entry: [u8; 16] name, u32 offset, u32 size;
///   payloads follow, each 4 KiB aligned.
fn make_bundle(target: &Path) -> Result<Vec<u8>, String> {
    make_bundle_of(target, SERVERS)
}

pub fn make_bundle_of(target: &Path, servers: &[&str]) -> Result<Vec<u8>, String> {
    let header = 12 + servers.len() * 24;
    let mut offset = header.div_ceil(4096) * 4096;
    let mut table = Vec::new();
    let mut payload = Vec::new();
    for name in servers {
        let path = target.join("x86_64-unknown-none/release").join(name);
        let tmp = target.join(format!("{name}.stripped"));
        strip_copy(&path, &tmp)?;
        let data = fs::read(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let mut n = [0u8; 16];
        n[..name.len().min(16)].copy_from_slice(&name.as_bytes()[..name.len().min(16)]);
        table.extend_from_slice(&n);
        table.extend_from_slice(&(offset as u32).to_le_bytes());
        table.extend_from_slice(&(data.len() as u32).to_le_bytes());
        let padded = data.len().div_ceil(4096) * 4096;
        payload.extend_from_slice(&data);
        payload.resize(payload.len() + padded - data.len(), 0);
        offset += padded;
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"ATRBUNDL");
    out.extend_from_slice(&(servers.len() as u32).to_le_bytes());
    out.extend_from_slice(&table);
    out.resize(header.div_ceil(4096) * 4096, 0);
    out.extend_from_slice(&payload);
    Ok(out)
}

fn test() -> Result<(), String> {
    let mut c = cargo();
    c.args(["test", "--workspace", "--exclude", "keel", "--exclude", "ignition", "--exclude", "x86"]);
    c.args(["--exclude", "rt", "--exclude", "virtio", "--exclude", "hello"]);
    for s in SERVERS {
        c.args(["--exclude", s]);
    }
    run_ok(c, "host tests")
}

/// The image may contain only code from this workspace.
fn provenance() -> Result<(), String> {
    let lock = fs::read_to_string(root().join("Cargo.lock")).unwrap_or_default();
    let foreign: Vec<&str> = lock
        .split("[[package]]")
        .filter(|p| p.contains("source = "))
        .filter_map(|p| p.lines().find(|l| l.starts_with("name = ")))
        .collect();
    if foreign.is_empty() {
        Ok(())
    } else {
        Err(format!("third-party crates are not allowed: {}", foreign.join(", ")))
    }
}

#[derive(Clone, Debug)]
enum Step {
    Expect(String),
    Type(String),
    /// The consent chord, Ctrl+Alt+Enter.
    Chord,
    /// One key by QEMU qcode name (tab, esc, …).
    Key(String),
    /// Type text without pressing Enter.
    Keys(String),
    /// Wait this many milliseconds, then kill QEMU outright (SIGKILL): a
    /// crash at an arbitrary point. Ends the run.
    Cut(u64),
    /// A raw QMP command (e.g. device_add to plug in a USB stick).
    Qmp(String),
    /// Wait for QEMU to exit by itself (the guest switched off). Ends the run.
    Exit,
}

struct RunOptions {
    steps: Vec<Step>,
    mock: bool,
    timeout: Duration,
    screenshot: Option<PathBuf>,
    interactive: bool,
    smp: String,
    mem: String,
    net: bool,
    fw_cfg: Vec<(String, PathBuf)>,
    fresh_vault: bool,
    media: bool,
    /// The Vault disk is an NVMe controller instead of virtio-blk.
    nvme: bool,
    /// Keyboard and stick on an xHCI controller (USB) instead of virtio.
    usb: bool,
    /// Type on q35's built-in PS/2 keyboard: no virtio or USB keyboard is added.
    ps2: bool,
    /// With --usb: put the keyboard and stick behind hubs (two tiers).
    hub: bool,
    /// With --usb --media: define the stick but don't plug it in at boot.
    stick_later: bool,
    /// The network card model: virtio-net-pci (default) or igb.
    nic: String,
    /// Boot from target/system.img (GPT: ESP, A/B slots, the Vault) instead
    /// of the dev ESP directory and vault.img.
    system: bool,
    /// Put a signed system image on the stick as atrium-update.img (a
    /// version label, or "evil" for one signed with another key).
    update: Option<String>,
    /// A TPM 2.0 (swtpm, CRB) whose state persists in target/run/tpm.
    tpm: bool,
    fresh_tpm: bool,
    /// Add a test lid device, "open" or "closed" (an SSDT compiled from xtask/acpi/lid.asl).
    lid: Option<String>,
}

const PLUG_STICK: &str = r#"{"execute":"device_add","arguments":{"driver":"usb-storage","bus":"xhci.0","drive":"media","id":"stick","serial":"atrium-usb"}}"#;
const PLUG_STICK_HUB: &str = r#"{"execute":"device_add","arguments":{"driver":"usb-storage","bus":"xhci.0","port":"1.3.1","drive":"media","id":"stick","serial":"atrium-usb"}}"#;
const UNPLUG_STICK: &str = r#"{"execute":"device_del","arguments":{"id":"stick"}}"#;

fn parse_run(args: &[String]) -> Result<RunOptions, String> {
    let mut o = RunOptions {
        steps: vec![],
        mock: false,
        timeout: Duration::from_secs(90),
        screenshot: None,
        interactive: false,
        smp: "4".into(),
        mem: "2G".into(),
        net: false,
        fw_cfg: vec![],
        fresh_vault: false,
        media: false,
        nvme: false,
        usb: false,
        ps2: false,
        hub: false,
        stick_later: false,
        nic: "virtio".into(),
        lid: None,
        system: false,
        update: None,
        tpm: false,
        fresh_tpm: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--expect" | "--after" => o.steps.push(Step::Expect(val()?)),
            "--type" => o.steps.push(Step::Type(val()?)),
            "--chord" => o.steps.push(Step::Chord),
            "--key" => o.steps.push(Step::Key(val()?)),
            "--keys" => o.steps.push(Step::Keys(val()?)),
            "--cut" => o.steps.push(Step::Cut(val()?.parse().map_err(|_| "--cut needs milliseconds")?)),
            "--qmp" => o.steps.push(Step::Qmp(val()?)),
            "--expect-exit" => o.steps.push(Step::Exit),
            "--plug-stick" => o.steps.push(Step::Qmp(if args.iter().any(|a| a == "--hub") { PLUG_STICK_HUB.into() } else { PLUG_STICK.into() })),
            "--unplug-stick" => o.steps.push(Step::Qmp(UNPLUG_STICK.into())),
            "--usb" => o.usb = true,
            "--hub" => o.hub = true,
            "--keyboard" => match val()?.as_str() {
                "ps2" => o.ps2 = true,
                "usb" => o.usb = true,
                "virtio" => {}
                k => return Err(format!("--keyboard: no {k} (ps2, usb or virtio)")),
            },
            "--system" => o.system = true,
            "--update-on-stick" => o.update = Some(val()?),
            "--tpm" => o.tpm = true,
            "--fresh-tpm" => o.fresh_tpm = true,
            "--show-recovery" => o.fw_cfg.push(("opt/atrium/show-recovery".into(), root().join("Cargo.toml"))),
            "--nic" => o.nic = val()?,
            "--lid" => o.lid = Some(val()?),
            "--stick-later" => o.stick_later = true,
            "--mock" => o.mock = true,
            "--fresh-vault" => o.fresh_vault = true,
            "--media" => o.media = true,
            "--nvme" => o.nvme = true,
            "--encrypt" => {
                // Dev only: ask for an encrypted Vault on a fresh disk.
                let dir = root().join("target/run");
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                fs::write(dir.join("encrypt"), b"1").map_err(|e| e.to_string())?;
                o.fw_cfg.push(("opt/atrium/encrypt".into(), dir.join("encrypt")));
            }
            "--timeout" => o.timeout = Duration::from_secs(val()?.parse().map_err(|_| "bad --timeout")?),
            "--screenshot" => o.screenshot = Some(PathBuf::from(val()?)),
            "--interactive" => o.interactive = true,
            "--smp" => o.smp = val()?,
            "--mem" => o.mem = val()?,
            "--net" => o.net = true,
            "--api-key-file" => o.fw_cfg.push(("opt/atrium/api-key".into(), PathBuf::from(val()?))),
            "--api-key-env" => {
                // Copies the key from an environment variable into a private
                // file under target/ for fw_cfg; it never enters the image.
                let var = val()?;
                let key = std::env::var(&var).map_err(|_| format!("environment variable {var} is not set"))?;
                let dir = root().join("target/run");
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join("api-key");
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut f = fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&path)
                        .map_err(|e| e.to_string())?;
                    f.write_all(key.trim().as_bytes()).map_err(|e| e.to_string())?;
                }
                o.fw_cfg.push(("opt/atrium/api-key".into(), path));
            }
            "--ca-file" => o.fw_cfg.push(("opt/atrium/ca".into(), PathBuf::from(val()?))),
            other => return Err(format!("unknown option {other}")),
        }
    }
    if o.steps.is_empty() && !o.interactive {
        o.steps.push(Step::Expect("Keel up".into()));
    }
    Ok(o)
}

/// `cargo xtask powercut`: crash Atrium partway through an import, again
/// and again at different points, and check after each crash that the Vault
/// opens, holds a whole prefix of the import, takes new writes, and survives
/// another reboot with them.
fn powercut(args: &[String]) -> Result<(), String> {
    let nvme = args.iter().any(|a| a == "--nvme");
    let rounds: u64 = args.iter().position(|a| a == "--rounds").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(6);
    let serial = root().join("target/run/serial.log");
    let boot = |steps: &[&str]| -> Result<String, String> {
        let mut a: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        if nvme {
            a.push("--nvme".into());
        }
        run(&a)?;
        let log = fs::read_to_string(&serial).map_err(|e| e.to_string())?;
        for bad in ["commit failed", "import failed", "Corrupt", "vault unreachable"] {
            if log.contains(bad) {
                return Err(format!("saw {bad:?} in the system log"));
            }
        }
        Ok(log)
    };
    // "vaultd: vault open on "…": N objects, …"
    let objects = |log: &str| -> Option<u64> {
        let at = log.find("vault open on")?;
        let rest = &log[at..];
        let rest = &rest[rest.find(": ")? + 2..];
        rest.split_whitespace().next()?.parse().ok()
    };
    // "bench: result view n=… value=K …" from `/do * where source ~ media | count`.
    let count = |log: &str| -> Option<u64> {
        let at = log.rfind("bench: result")?;
        let line = log[at..].lines().next()?;
        line.split_whitespace().find_map(|w| w.strip_prefix("value=")).and_then(|n| n.parse().ok())
    };
    let mut table = Vec::new();
    for round in 0..rounds {
        // Spread the cuts over the import's writes, from the moment the first
        // batch is stored (the writes take about half a second in TCG).
        let cut = (round * 619 % 700).to_string();
        println!("== round {}: power cut {cut} ms after the first batch is stored ==", round + 1);
        let log = boot(&["--media", "--fresh-vault", "--timeout", "120", "--expect", "attached (500 files)", "--type", "import", "--expect", "importing: first", "--cut", &cut])?;
        let finished = log.contains("mediad: imported 500 files");
        // After the crash: the Vault opens, and the import is a whole prefix.
        let log = boot(&["--media", "--timeout", "180", "--expect", "vault open on", "--expect", "attached (500 files)", "--type", "/do * where source ~ media | count", "--expect", "bench: result"])?;
        let before = objects(&log).ok_or("no \"vault open\" line after the crash")?;
        let kept = count(&log).ok_or("no count after the crash")?;
        if kept > 500 || (finished && kept != 500) {
            return Err(format!("round {}: {kept} imported objects after the crash (finished: {finished})", round + 1));
        }
        // It still takes writes: import again, then reboot and count.
        let log = boot(&["--media", "--timeout", "180", "--expect", "vault open on", "--expect", "attached (500 files)", "--type", "import", "--expect", "conductor: imported 500 files"])?;
        let _ = log;
        let log = boot(&["--media", "--timeout", "180", "--expect", "vault open on", "--expect", "attached (500 files)", "--type", "/do * where source ~ media | count", "--expect", "bench: result"])?;
        let after = objects(&log).ok_or("no \"vault open\" line after the second import")?;
        let total = count(&log).ok_or("no count after the second import")?;
        if total != kept + 500 || after < before + 500 {
            return Err(format!("round {}: {kept} + 500 imported objects became {total} ({before} → {after} objects)", round + 1));
        }
        table.push((cut, finished, before, kept, total));
    }
    println!("\npower cuts ({}):", if nvme { "Vault on NVMe" } else { "Vault on virtio-blk" });
    println!("  cut after first batch   import finished   objects at reopen   imported kept   after re-import");
    for (cut, finished, before, kept, total) in &table {
        println!("  {cut:>18} ms   {:<17} {before:>17}   {kept:>13}   {total:>15}", if *finished { "yes" } else { "no" });
    }
    println!("all {} rounds recovered", table.len());
    Ok(())
}

const MOCK_PORT: u16 = 18443;

/// Starts the dev-only mock Messages API and points the guest at it.
fn start_mock(o: &mut RunOptions) -> Result<Child, String> {
    let dir = root().join("target/mock");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    if !cert.exists() {
        let status = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=mock.atrium.test"])
            .args(["-addext", "subjectAltName=DNS:mock.atrium.test", "-addext", "basicConstraints=critical,CA:TRUE"])
            .arg("-keyout").arg(&key).arg("-out").arg(&cert)
            .stdout(Stdio::null()).stderr(Stdio::null())
            .status()
            .map_err(|e| format!("openssl: {e}"))?;
        if !status.success() {
            return Err("cannot create the mock certificate".into());
        }
    }
    fs::write(dir.join("host"), "mock.atrium.test").map_err(|e| e.to_string())?;
    // 10.0.2.2 is the host as seen from QEMU user networking.
    fs::write(dir.join("addr"), format!("10.0.2.2:{MOCK_PORT}")).map_err(|e| e.to_string())?;
    o.fw_cfg.retain(|(n, _)| n != "opt/atrium/ca");
    o.fw_cfg.push(("opt/atrium/ca".into(), cert.clone()));
    o.fw_cfg.push(("opt/atrium/api-host".into(), dir.join("host")));
    o.fw_cfg.push(("opt/atrium/api-addr".into(), dir.join("addr")));
    o.net = true;
    let child = Command::new("python3")
        .arg(root().join("xtask/mock_claude.py"))
        .arg(&cert).arg(&key).arg(MOCK_PORT.to_string())
        .arg(root().join("bench/tasks.txt"))
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| format!("starting the mock: {e}"))?;
    sleep(Duration::from_millis(500));
    Ok(child)
}

/// Builds a fresh, writable FAT16 "USB stick" image holding the corpus, with
/// the host's mkfs.fat and mcopy (modification times preserved).
pub fn stick_image(corpus: &Path) -> Result<PathBuf, String> {
    let img = root().join("target/media.img");
    let _ = fs::remove_file(&img);
    let ok = |c: &mut Command, what: &str| -> Result<(), String> {
        let out = c.env("MTOOLS_SKIP_CHECK", "1").env("LC_ALL", "C.UTF-8").output().map_err(|e| format!("{what}: {e}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("{what}: {}", String::from_utf8_lossy(&out.stderr))) }
    };
    ok(Command::new("mkfs.fat").args(["-C", "-F", "16", "-n", "ATRIUM-USB"]).arg(&img).arg("65536"), "mkfs.fat")?;
    let mut entries: Vec<PathBuf> = fs::read_dir(corpus).map_err(|e| e.to_string())?.map(|e| e.unwrap().path()).collect();
    entries.sort();
    ok(Command::new("mcopy").args(["-s", "-m", "-i"]).arg(&img).args(&entries).arg("::/"), "mcopy")?;
    Ok(img)
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut o = parse_run(args)?;
    let mut mock = if o.mock { Some(start_mock(&mut o)?) } else { None };
    let result = run_qemu(&o);
    if let Some(m) = mock.as_mut() {
        let _ = m.kill();
        let _ = m.wait();
    }
    let _ = fs::remove_file(root().join("target/run/api-key"));
    result
}

fn run_qemu(o: &RunOptions) -> Result<(), String> {
    let run_dir = root().join("target/run");
    fs::create_dir_all(&run_dir).map_err(|e| e.to_string())?;
    let serial = run_dir.join("serial.log");
    let qmp = run_dir.join("qmp.sock");
    let vars = run_dir.join("ovmf_vars.fd");
    let _ = fs::remove_file(&serial);
    let _ = fs::remove_file(&qmp);
    copy(Path::new(OVMF_VARS), &vars)?;
    fs::write(&serial, b"").map_err(|e| e.to_string())?;

    let esp = root().join("target/esp");
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-machine", "q35", "-cpu", "max", "-smp", &o.smp, "-m", &o.mem]);
    cmd.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={OVMF_CODE}")]);
    cmd.args(["-drive", &format!("if=pflash,format=raw,file={}", vars.display())]);
    if !o.system {
        // The ESP is served read-only from target/esp through QEMU's virtual FAT.
        cmd.args(["-drive", &format!("if=none,id=esp,format=raw,readonly=on,file=fat:{}", esp.display())]);
        cmd.args(["-device", "virtio-blk-pci,drive=esp,bootindex=1"]);
    }
    cmd.args(["-serial", &format!("file:{}", serial.display())]);
    cmd.args(["-qmp", &format!("unix:{},server=on,wait=off", qmp.display())]);
    cmd.args(["-vga", "std", "-display", "none", "-no-reboot"]);
    if o.net {
        cmd.args(["-netdev", "user,id=n0"]);
        match o.nic.as_str() {
            "virtio" => cmd.args(["-device", "virtio-net-pci,netdev=n0,disable-legacy=on"]),
            model => cmd.args(["-device", &format!("{model},netdev=n0")]),
        };
    } else {
        cmd.args(["-nic", "none"]);
    }
    // The machine's i8042 and PS/2 keyboard are always there (q35); QMP
    // keys go to the keyboard added last, so to type on PS/2 add none.
    if o.usb {
        cmd.args(["-device", "qemu-xhci,id=xhci,addr=0x7"]);
        if o.hub {
            // Two tiers: a hub on root port 1, another on its port 3.
            cmd.args(["-device", "usb-hub,bus=xhci.0,port=1,id=hub1", "-device", "usb-hub,bus=xhci.0,port=1.3,id=hub2"]);
        }
        if !o.ps2 {
            let at = if o.hub { ",port=1.1" } else { "" };
            cmd.args(["-device", &format!("usb-kbd,bus=xhci.0{at}")]);
        }
    } else if !o.ps2 {
        cmd.args(["-device", "virtio-keyboard-pci,disable-legacy=on"]);
    }
    // The Vault disk persists across runs (64 MiB raw image). With --system,
    // the system disk (GPT, A/B slots, the Vault partition) takes its place
    // and is also the boot disk.
    let vault = if o.system { root().join("target/system.img") } else { run_dir.join("vault.img") };
    if o.system && !vault.exists() {
        return Err("no target/system.img: run `cargo xtask disk` first".into());
    }
    if !o.system && (o.fresh_vault || !vault.exists()) {
        let f = fs::File::create(&vault).map_err(|e| e.to_string())?;
        f.set_len(64 << 20).map_err(|e| e.to_string())?;
    }
    cmd.args(["-drive", &format!("if=none,id=vault,format=raw,file={}", vault.display())]);
    let boot = if o.system { ",bootindex=1" } else { "" };
    if o.nvme {
        cmd.args(["-device", &format!("nvme,drive=vault,serial=atrium-nvme,addr=0x8{boot}")]);
    } else {
        cmd.args(["-device", &format!("virtio-blk-pci,drive=vault,disable-legacy=on,serial=atrium-vault,addr=0x8{boot}")]);
    }
    if o.media {
        let media = root().join("target/media");
        let n = corpus::build(&media)?;
        let img = stick_image(&media)?;
        println!("  media: {n}-file corpus on a FAT16 stick image {}", img.display());
        if let Some(version) = &o.update {
            let update = if version == "evil" {
                sysimage::image::build(b"not keel", b"not a bundle", "evil", &[0x5A; 32])
            } else {
                ab::system_image(version, &[])?
            };
            let file = run_dir.join("atrium-update.img");
            fs::write(&file, &update).map_err(|e| e.to_string())?;
            let out = Command::new("mcopy").env("MTOOLS_SKIP_CHECK", "1").arg("-i").arg(&img).arg(&file).arg("::/atrium-update.img").output().map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!("mcopy: {}", String::from_utf8_lossy(&out.stderr)));
            }
            println!("  media: atrium-update.img ({version}, {} KiB) on the stick", update.len() / 1024);
        }
        if !o.usb {
            cmd.args(["-drive", &format!("if=none,id=media,format=raw,file={}", img.display())]);
            cmd.args(["-device", "virtio-blk-pci,drive=media,disable-legacy=on,serial=atrium-import,addr=0x9"]);
        } else {
            // A block node (not -drive), so it outlives unplugging the stick.
            cmd.args(["-blockdev", &format!("driver=raw,node-name=media,file.driver=file,file.filename={}", img.display())]);
        }
        if o.usb && !o.stick_later {
            let at = if o.hub { ",port=1.3.1" } else { "" };
            cmd.args(["-device", &format!("usb-storage,bus=xhci.0,drive=media,id=stick,serial=atrium-usb{at}")]);
        }
    }
    if let Some(state) = &o.lid {
        // iasl is a dev tool, like mkfs.fat: it compiles our test table.
        let out = run_dir.join("lid");
        let mut iasl = Command::new("iasl");
        if state == "closed" {
            iasl.args(["-D", "CLOSED"]);
        }
        let status = iasl.arg("-p").arg(&out).arg(root().join("xtask/acpi/lid.asl")).stdout(Stdio::null()).status().map_err(|e| format!("iasl: {e}"))?;
        if !status.success() {
            return Err("iasl couldn't compile xtask/acpi/lid.asl".into());
        }
        cmd.args(["-acpitable", &format!("file={}", out.with_extension("aml").display())]);
    }
    for (name, path) in &o.fw_cfg {
        cmd.args(["-fw_cfg", &format!("name={name},file={}", path.display())]);
    }
    // A software TPM (swtpm, a dev tool) on a socket; QEMU exposes it as a
    // CRB device and OVMF measures the firmware and Ignition into it.
    let mut swtpm = None;
    if o.tpm {
        let state = run_dir.join("tpm");
        if o.fresh_tpm {
            let _ = fs::remove_dir_all(&state);
        }
        fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let sock = run_dir.join("swtpm.sock");
        let _ = fs::remove_file(&sock);
        let child = Command::new("swtpm")
            .args(["socket", "--tpm2", "--terminate"])
            .arg("--tpmstate")
            .arg(format!("dir={}", state.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", sock.display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("swtpm: {e}"))?;
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            sleep(Duration::from_millis(50));
        }
        cmd.args(["-chardev", &format!("socket,id=chrtpm,path={}", sock.display())]);
        cmd.args(["-tpmdev", "emulator,id=tpm0,chardev=chrtpm", "-device", "tpm-crb,tpmdev=tpm0"]);
        swtpm = Some(child);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let start = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("starting qemu: {e}"))?;
    let result = supervise(&mut child, o, &serial, &qmp, start);
    let _ = child.kill();
    let _ = child.wait();
    if let Some(mut t) = swtpm {
        // It exits when QEMU lets go; give it a moment to save its state.
        for _ in 0..40 {
            if t.try_wait().ok().flatten().is_some() {
                break;
            }
            sleep(Duration::from_millis(50));
        }
        let _ = t.kill();
        let _ = t.wait();
    }
    if result.is_err() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        if !err.trim().is_empty() {
            eprintln!("qemu stderr:\n{err}");
        }
    }
    result
}

fn supervise(child: &mut Child, o: &RunOptions, serial: &Path, qmp: &Path, start: Instant) -> Result<(), String> {
    let mut printed = 0usize;
    let mut phase = 0usize; // index into the steps
    let mut search_from = 0usize;
    let mut qmp_conn: Option<Qmp> = None;
    loop {
        let log = fs::read_to_string(serial).unwrap_or_default();
        if log.len() > printed {
            let end = log.rfind('\n').map_or(printed, |i| i + 1).max(printed);
            for line in log[printed..end].lines() {
                let clean = strip_ansi(line);
                if !clean.trim().is_empty() {
                    println!("  {:>6.2}s | {clean}", start.elapsed().as_secs_f64());
                }
            }
            printed = end;
        }
        if let Some(m) = FAILURE_MARKERS.iter().find(|m| log.contains(*m)) {
            sleep(Duration::from_millis(300));
            let tail = fs::read_to_string(serial).unwrap_or_default();
            for line in tail[printed.min(tail.len())..].lines() {
                println!("  {:>6.2}s | {line}", start.elapsed().as_secs_f64());
            }
            if let Some(path) = &o.screenshot {
                let _ = connect_qmp(&mut qmp_conn, qmp).and_then(|q| q.screendump(path));
            }
            return Err(format!("boot failed: saw {m:?}"));
        }
        // Checked again after the steps, so log lines printed just before
        // QEMU went away still count.
        let exited = child.try_wait().ok().flatten();
        if o.interactive && exited.is_some() {
            return Ok(());
        }
        if !o.interactive {
            // Run the steps in order: wait for each expectation (searching only
            // after the previous match), then type when a Type step comes up.
            while phase < o.steps.len() {
                match &o.steps[phase] {
                    Step::Expect(e) => match log[search_from..].find(e.as_str()) {
                        Some(i) => {
                            search_from += i + e.len();
                            println!("  ✓ saw {e:?} after {:.2}s", start.elapsed().as_secs_f64());
                            phase += 1;
                        }
                        None => break,
                    },
                    Step::Type(text) => {
                        let q = connect_qmp(&mut qmp_conn, qmp)?;
                        q.type_text(text)?;
                        println!("  ⌨ typed {text:?} + Enter");
                        phase += 1;
                    }
                    Step::Key(name) => {
                        let q = connect_qmp(&mut qmp_conn, qmp)?;
                        q.command(&format!(r#"{{"execute":"send-key","arguments":{{"keys":[{{"type":"qcode","data":"{name}"}}]}}}}"#))?;
                        println!("  ⌨ pressed {name}");
                        sleep(Duration::from_millis(150));
                        phase += 1;
                    }
                    Step::Keys(text) => {
                        let q = connect_qmp(&mut qmp_conn, qmp)?;
                        q.type_chars(text)?;
                        println!("  ⌨ typed {text:?}");
                        phase += 1;
                    }
                    Step::Cut(ms) => {
                        sleep(Duration::from_millis(*ms));
                        let _ = child.kill();
                        let _ = child.wait();
                        println!("  ✂ cut the power after {ms} ms ({:.2}s)", start.elapsed().as_secs_f64());
                        return Ok(());
                    }
                    Step::Exit => break, // checked above, once QEMU has gone
                    Step::Qmp(cmd) => {
                        let q = connect_qmp(&mut qmp_conn, qmp)?;
                        q.command(cmd)?;
                        println!("  ⚙ qmp {cmd}");
                        phase += 1;
                    }
                    Step::Chord => {
                        let q = connect_qmp(&mut qmp_conn, qmp)?;
                        q.command(r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ctrl"},{"type":"qcode","data":"alt"},{"type":"qcode","data":"ret"}],"hold-time":60}}"#)?;
                        println!("  ⌨ pressed Ctrl+Alt+Enter");
                        phase += 1;
                    }
                }
            }
            if let Some(status) = exited {
                if matches!(o.steps.get(phase), Some(Step::Exit)) {
                    println!("  ⏻ QEMU exited by itself ({status}) after {:.2}s", start.elapsed().as_secs_f64());
                    return Ok(());
                }
                return Err(format!("qemu exited early ({status})"));
            }
            if phase == o.steps.len() {
                if let Some(path) = &o.screenshot {
                    sleep(Duration::from_millis(500));
                    let q = connect_qmp(&mut qmp_conn, qmp)?;
                    q.screendump(path)?;
                    println!("  📷 screenshot saved to {}", path.display());
                }
                if let Ok(q) = connect_qmp(&mut qmp_conn, qmp) {
                    let _ = q.command(r#"{"execute":"quit"}"#);
                }
                println!("  run ok in {:.2}s", start.elapsed().as_secs_f64());
                return Ok(());
            }
        }
        if !o.interactive && start.elapsed() > o.timeout {
            if let Some(path) = &o.screenshot {
                let _ = connect_qmp(&mut qmp_conn, qmp).and_then(|q| q.screendump(path));
            }
            let missing: Vec<&Step> = o.steps.iter().skip(phase).collect();
            return Err(format!("timed out after {:?} waiting for {missing:?}", o.timeout));
        }
        sleep(Duration::from_millis(50));
    }
}

/// Removes terminal escape sequences the firmware writes to the serial port.
fn strip_ansi(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

struct Qmp {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

fn connect_qmp<'a>(slot: &'a mut Option<Qmp>, path: &Path) -> Result<&'a mut Qmp, String> {
    if slot.is_none() {
        let stream = UnixStream::connect(path).map_err(|e| format!("qmp connect: {e}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut q = Qmp { stream, reader };
        q.read_reply()?; // greeting
        q.command(r#"{"execute":"qmp_capabilities"}"#)?;
        *slot = Some(q);
    }
    Ok(slot.as_mut().unwrap())
}

impl Qmp {
    fn read_reply(&mut self) -> Result<String, String> {
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line).map_err(|e| format!("qmp read: {e}"))? == 0 {
                return Err("qmp closed".into());
            }
            if line.contains("\"event\"") {
                continue;
            }
            if line.contains("\"error\"") {
                return Err(format!("qmp error: {}", line.trim()));
            }
            return Ok(line);
        }
    }

    fn command(&mut self, json: &str) -> Result<String, String> {
        self.stream.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
        self.stream.write_all(b"\n").map_err(|e| e.to_string())?;
        self.read_reply()
    }

    fn screendump(&mut self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap().join(path) };
        self.command(&format!(
            r#"{{"execute":"screendump","arguments":{{"filename":"{}","format":"png"}}}}"#,
            abs.display()
        ))?;
        Ok(())
    }

    /// Types text through QMP key events (US layout), then Enter.
    fn type_text(&mut self, text: &str) -> Result<(), String> {
        self.type_chars(text)?;
        self.command(r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ret"}]}}"#)?;
        Ok(())
    }

    fn type_chars(&mut self, text: &str) -> Result<(), String> {
        for c in text.chars() {
            let (key, shift) = qcode(c).ok_or(format!("cannot type {c:?}"))?;
            let keys = if shift {
                format!(r#"[{{"type":"qcode","data":"shift"}},{{"type":"qcode","data":"{key}"}}]"#)
            } else {
                format!(r#"[{{"type":"qcode","data":"{key}"}}]"#)
            };
            self.command(&format!(r#"{{"execute":"send-key","arguments":{{"keys":{keys},"hold-time":30}}}}"#))?;
            sleep(Duration::from_millis(40));
        }
        Ok(())
    }
}

fn qcode(c: char) -> Option<(String, bool)> {
    let plain = |s: &str| Some((s.to_string(), false));
    let shifted = |s: &str| Some((s.to_string(), true));
    match c {
        'a'..='z' | '0'..='9' => plain(&c.to_string()),
        'A'..='Z' => shifted(&c.to_ascii_lowercase().to_string()),
        ' ' => plain("spc"),
        '.' => plain("dot"),
        ',' => plain("comma"),
        '-' => plain("minus"),
        '=' => plain("equal"),
        '/' => plain("slash"),
        ';' => plain("semicolon"),
        '\'' => plain("apostrophe"),
        '?' => shifted("slash"),
        '!' => shifted("1"),
        ':' => shifted("semicolon"),
        '"' => shifted("apostrophe"),
        '(' => shifted("9"),
        ')' => shifted("0"),
        '@' => shifted("2"),
        '|' => shifted("backslash"),
        '~' => shifted("grave_accent"),
        '_' => shifted("minus"),
        '+' => shifted("equal"),
        '<' => shifted("comma"),
        '>' => shifted("dot"),
        '*' => shifted("8"),
        '#' => shifted("3"),
        _ => None,
    }
}
