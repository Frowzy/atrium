//! vaultd: owns the Vault disk (virtio-blk) and serves the object store to
//! its clients. Requests that arrive together are committed together (one
//! flush), and replies go out only after the data is durable.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use rt::proto::{Reader, Writer, vault as msg};
use rt::{Bootstrap, Error, Handle, println};
use vault::{BlockDevice, Change, Cond, Query, Vault};
use virtio::blk::Blk;

mod keys;

rt::entry!(main);

/// The disk: NVMe on real machines, virtio-blk in plain QEMU.
enum Dev {
    Virtio(Blk),
    Nvme(nvme::Nvme),
}

impl Dev {
    fn sectors(&self) -> u64 {
        match self {
            Dev::Virtio(b) => b.sectors,
            Dev::Nvme(n) => n.sectors,
        }
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), vault::Error> {
        match self {
            Dev::Virtio(b) => b.read(sector, buf).map_err(|_| vault::Error::Io),
            Dev::Nvme(n) => n.read(sector, buf).map_err(|_| vault::Error::Io),
        }
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), vault::Error> {
        match self {
            Dev::Virtio(b) => b.write(sector, buf).map_err(|_| vault::Error::Io),
            Dev::Nvme(n) => n.write(sector, buf).map_err(|_| vault::Error::Io),
        }
    }
    fn flush(&mut self) -> Result<(), vault::Error> {
        match self {
            Dev::Virtio(b) => b.flush().map_err(|_| vault::Error::Io),
            Dev::Nvme(n) => n.flush().map_err(|_| vault::Error::Io),
        }
    }
}

/// What the Vault sees: the whole disk, or on an A/B system disk its
/// "atrium-vault" partition. `boot` is the boot control block's sector.
struct Disk {
    dev: Dev,
    first: u64,
    sectors: u64,
    boot: Option<u64>,
    /// The A and B slots: (first LBA, sectors).
    slots: Option<[(u64, u64); 2]>,
    /// An install in progress: (slot, bytes expected, bytes written).
    install: Option<(u8, u64, u64)>,
}

impl Disk {
    /// Looks for Atrium's GPT; without one, the Vault is the whole disk.
    fn new(dev: Dev) -> Disk {
        let whole = dev.sectors();
        let mut d = Disk { first: 0, sectors: whole, boot: None, slots: None, install: None, dev };
        let mut lba1 = alloc::vec![0u8; 512];
        if d.dev.read(1, &mut lba1).is_err() {
            return d;
        }
        let Some(t) = sysimage::gpt::header(&lba1) else { return d };
        let mut entries = alloc::vec![0u8; (t.count as usize * t.entry_size as usize).div_ceil(512) * 512];
        if d.dev.read(t.entries_lba, &mut entries).is_err() {
            return d;
        }
        if let Some(p) = sysimage::gpt::find(&entries, &t, "atrium-vault") {
            d.first = p.first;
            d.sectors = p.sectors();
            println!("vaultd: system disk: the Vault is the \"atrium-vault\" partition ({} MiB)", p.sectors() / 2048);
        }
        d.boot = sysimage::gpt::find(&entries, &t, "atrium-boot").map(|p| p.first);
        if let (Some(a), Some(b)) = (sysimage::gpt::find(&entries, &t, "atrium-a"), sysimage::gpt::find(&entries, &t, "atrium-b")) {
            d.slots = Some([(a.first, a.sectors()), (b.first, b.sectors())]);
        }
        d
    }

    fn bcb(&mut self) -> Result<(u64, sysimage::bcb::Bcb), String> {
        let at = self.boot.ok_or("not an A/B system disk")?;
        let mut sector = alloc::vec![0u8; 512];
        self.dev.read(at, &mut sector).map_err(|e| alloc::format!("{e:?}"))?;
        Ok((at, sysimage::bcb::Bcb::decode(&sector).ok_or("the boot control block is damaged")?))
    }

    /// One step of writing a new image into the slot that isn't running.
    fn install(&mut self, step: u8, size_or_offset: u64, data: &[u8]) -> Result<String, String> {
        let slots = self.slots.ok_or("not an A/B system disk")?;
        match step {
            0 => {
                let (_, b) = self.bcb()?;
                let target = 1 - b.active;
                if size_or_offset.div_ceil(512) + 1 > slots[target as usize].1 {
                    return Err(String::from("the image is bigger than its slot"));
                }
                self.install = Some((target, size_or_offset, 0));
                Ok(alloc::format!("writing slot {}", if target == 0 { "A" } else { "B" }))
            }
            1 => {
                let (target, size, written) = self.install.ok_or("no install in progress")?;
                if size_or_offset % 512 != 0 || size_or_offset + data.len() as u64 > size {
                    return Err(String::from("install data out of order"));
                }
                let mut buf = data.to_vec();
                buf.resize(buf.len().div_ceil(512) * 512, 0);
                self.dev.write(slots[target as usize].0 + size_or_offset / 512, &buf).map_err(|e| alloc::format!("{e:?}"))?;
                self.install = Some((target, size, written + data.len() as u64));
                Ok(String::new())
            }
            _ => {
                let (target, size, written) = self.install.take().ok_or("no install in progress")?;
                if written != size {
                    return Err(alloc::format!("only {written} of {size} bytes arrived"));
                }
                self.dev.flush().map_err(|e| alloc::format!("{e:?}"))?;
                let (at, b) = self.bcb()?;
                self.dev.write(at, &b.install(target).encode()).map_err(|e| alloc::format!("{e:?}"))?;
                self.dev.flush().map_err(|e| alloc::format!("{e:?}"))?;
                let name = if target == 0 { "A" } else { "B" };
                println!("vaultd: wrote {size} bytes into slot {name}; it boots next, on trial");
                Ok(alloc::format!("installed into slot {name}; it boots next, on trial"))
            }
        }
    }

    /// Marks the running slot good in the boot control block.
    fn boot_good(&mut self) -> Result<String, String> {
        let Some(at) = self.boot else { return Ok(String::from("not an A/B system disk")) };
        let mut sector = alloc::vec![0u8; 512];
        self.dev.read(at, &mut sector).map_err(|e| alloc::format!("{e:?}"))?;
        let b = sysimage::bcb::Bcb::decode(&sector).ok_or("the boot control block is damaged")?;
        let name = if b.active == 0 { "A" } else { "B" };
        if b.good[b.active as usize] {
            return Ok(alloc::format!("slot {name} was already known good"));
        }
        let g = b.mark_good();
        self.dev.write(at, &g.encode()).map_err(|e| alloc::format!("{e:?}"))?;
        self.dev.flush().map_err(|e| alloc::format!("{e:?}"))?;
        Ok(alloc::format!("slot {name} confirmed good"))
    }
}

impl BlockDevice for Disk {
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), vault::Error> {
        self.dev.read(self.first + sector, buf)
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), vault::Error> {
        self.dev.write(self.first + sector, buf)
    }
    fn flush(&mut self) -> Result<(), vault::Error> {
        self.dev.flush()
    }
}

/// A Vault waiting for its passphrase.
struct Locked {
    disk: Disk,
    new: bool,
    /// Keys sealed to the TPM (None: a passphrase-only Vault).
    area: Option<keys::KeyArea>,
}

type Chip = tpm::Tpm<keys::Crb>;

fn open_tpm(boot: &mut Bootstrap) -> Option<Chip> {
    let mem = boot.take("tpm")?;
    let phys = boot.config_str("tpm.phys").and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())?;
    let (base, _) = rt::mem_map(mem).ok()?;
    let mut chip = tpm::Tpm::new(keys::Crb { base, phys });
    if let Err(e) = chip.startup() {
        println!("vaultd: the TPM didn't start: {e:?}");
        return None;
    }
    match chip.pcr_read(&[0, 2, 4, 7, 9]) {
        Ok(v) => {
            let short: Vec<String> = v.iter().map(|d| crypto::hex(&d[..3])).collect();
            println!("vaultd: TPM 2.0 ready (CRB); PCRs 0,2,4,7,9 begin {}", short.join(" "));
            Some(chip)
        }
        Err(e) => {
            println!("vaultd: the TPM didn't answer: {e:?}");
            None
        }
    }
}

fn main(mut boot: Bootstrap) {
    let dev = boot.take("device").expect("no vault disk");
    let mut chip = open_tpm(&mut boot);
    let show_recovery = boot.config_str("vault.show-recovery").is_some();
    let clients: Vec<Handle> = (0..8).filter_map(|i| boot.take(&alloc::format!("client{i}"))).collect();
    let is_nvme = rt::pci::info(dev).is_ok_and(|(_, _, class, sub)| (class, sub) == (0x01, 0x08));
    let (mut disk, serial) = if is_nvme {
        match nvme::Nvme::open(dev) {
            Ok(n) => {
                println!("vaultd: NVMe controller ready: {} sectors of 512 bytes", n.sectors);
                let serial = n.serial.clone();
                (Disk::new(Dev::Nvme(n)), serial)
            }
            Err(e) => {
                println!("vaultd: NVMe setup failed: {e:?}");
                return;
            }
        }
    } else {
        match Blk::open(dev) {
            Ok(mut b) => {
                let serial = b.id();
                (Disk::new(Dev::Virtio(b)), serial)
            }
            Err(e) => {
                println!("vaultd: disk setup failed: {e:?}");
                return;
            }
        }
    };
    let t0 = rt::now_us();
    // An encrypted vault (or a new one, when asked to encrypt) waits locked
    // for its passphrase, which reaches us only from the broker.
    let encrypt = boot.config_str("vault.encrypt").is_some();
    let kind = Vault::inspect(&mut disk).unwrap_or(vault::Kind::Unformatted);
    let mut locked: Option<Locked> = None;
    let mut vault = None;
    match kind {
        vault::Kind::Encrypted => {
            let area = Vault::<Disk>::key_area(&mut disk).ok().flatten().and_then(|a| keys::KeyArea::decode(&a));
            println!(
                "vaultd: vault on {serial:?} is encrypted{}; locked until the broker unlocks it",
                if area.is_some() { ", its key sealed to the TPM" } else { "" }
            );
            locked = Some(Locked { disk, new: false, area });
        }
        vault::Kind::Unformatted if encrypt => {
            println!(
                "vaultd: disk {serial:?} has no vault; it will be encrypted with the passphrase the person chooses{}",
                if chip.is_some() { ", sealed to this machine's TPM" } else { "" }
            );
            locked = Some(Locked { disk, new: true, area: None });
        }
        _ => match Vault::open_or_format(disk, rt::random_u64(), rt::unix_time()) {
            Ok((v, formatted)) => {
                if formatted {
                    println!("vaultd: disk {serial:?} had no vault; formatted a new one");
                }
                announce(&v, &serial, t0);
                vault = Some(v);
            }
            Err(e) => {
                println!("vaultd: cannot open vault: {e:?}");
                return;
            }
        },
    }

    loop {
        let Ok(i) = rt::wait(&clients, None) else { return };
        let ch = clients[i];
        let mut replies = Vec::new();
        let mut wrote = false;
        loop {
            match rt::try_recv(ch) {
                Ok((data, _)) => {
                    let reply = match vault.as_mut() {
                        Some(v) => {
                            let (reply, w) = handle(v, &data);
                            wrote |= w;
                            reply
                        }
                        None => {
                            let t_open = rt::now_us();
                            let (reply, opened) = handle_locked(&mut locked, &data, &serial, chip.as_mut(), show_recovery);
                            if let Some(v) = opened {
                                announce(&v, &serial, t_open);
                                vault = Some(v);
                                // Done with the TPM until the next boot: an orderly
                                // shutdown now, so resets later don't count as
                                // guesses against the passphrase.
                                if let Some(mut c) = chip.take() {
                                    match c.shutdown() {
                                        Ok(()) => println!("vaultd: done with the TPM until the next boot (orderly shutdown)"),
                                        Err(e) => println!("vaultd: the TPM didn't take the shutdown: {e:?}"),
                                    }
                                }
                            }
                            reply
                        }
                    };
                    replies.push(reply);
                }
                Err(Error::ShouldWait) => break,
                Err(_) => break,
            }
        }
        if wrote {
            if let Some(v) = vault.as_mut() {
                if let Err(e) = v.commit() {
                    println!("vaultd: commit failed: {e:?}");
                }
            }
        }
        for r in replies {
            let _ = rt::send(ch, &r, &[]);
        }
    }
}

/// PBKDF2 rounds for new vaults: slow enough to make guessing costly,
/// fast enough to unlock in a few seconds even under emulation.
const KDF_ITERATIONS: u32 = 100_000;

fn announce(v: &Vault<Disk>, serial: &str, t0: u64) {
    let s = v.stats();
    println!(
        "vaultd: vault open on {serial:?}{}: {} objects, {} versions, {} KiB of {} MiB used (opened in {} ms)",
        if v.is_encrypted() { " (encrypted)" } else { "" },
        s.objects,
        s.versions,
        s.used_bytes / 1024,
        s.capacity_bytes >> 20,
        (rt::now_us() - t0) / 1000
    );
}

/// Requests while locked: only the lock state and the passphrase.
fn handle_locked(locked: &mut Option<Locked>, data: &[u8], serial: &str, chip: Option<&mut Chip>, show_recovery: bool) -> (Vec<u8>, Option<Vault<Disk>>) {
    let Some(r) = Reader::new(data) else { return (err(0, "malformed"), None) };
    let req = r.u32(msg::REQ).unwrap_or(0);
    let new = locked.as_ref().is_some_and(|l| l.new);
    let ok = |text: &str| Writer::new(msg::OK).u32(msg::REQ, req).str(msg::TEXT, text).finish();
    match r.kind {
        msg::LOCK_STATE => (Writer::new(msg::OK).u32(msg::REQ, req).u8(msg::FLAG, if new { 2 } else { 1 }).finish(), None),
        msg::UNLOCK => {
            let pass = r.get(msg::TEXT).unwrap_or(&[]).to_vec();
            let Some(mut l) = locked.take() else { return (err(req, "not locked"), None) };
            let t = rt::now_us();
            // A new Vault on a machine with a TPM: sealed, with a recovery key.
            if l.new {
                if let Some(chip) = chip {
                    let made = keys::create(chip, &pass).and_then(|(master, area, recovery)| {
                        Vault::format_keyed(l.disk, rt::random_u64(), rt::unix_time(), &master, &area.encode())
                            .map(|v| (v, recovery))
                            .map_err(|e| alloc::format!("{e:?}"))
                    });
                    println!("vaultd: keys made and sealed in {} ms", (rt::now_us() - t) / 1000);
                    return match made {
                        Ok((v, recovery)) => {
                            println!("vaultd: {serial:?} encrypted with a new passphrase; its key is sealed to this machine's TPM (PCRs 0, 2, 4, 7)");
                            if show_recovery {
                                println!("vaultd: [dev] recovery key {recovery}");
                            }
                            (ok(&recovery), Some(v))
                        }
                        Err(e) => (err_text(req, &e), None),
                    };
                }
                let result = Vault::format_encrypted(l.disk, rt::random_u64(), rt::unix_time(), &pass, KDF_ITERATIONS);
                println!("vaultd: key derivation took {} ms", (rt::now_us() - t) / 1000);
                return match result {
                    Ok(v) => {
                        println!("vaultd: {serial:?} encrypted with a new passphrase");
                        (ok(""), Some(v))
                    }
                    Err(e) => (err(req, e), None),
                };
            }
            // A Vault sealed to the TPM.
            if let Some(area) = &l.area {
                let result = keys::unlock(chip, area, &pass);
                println!("vaultd: key derivation and unsealing took {} ms", (rt::now_us() - t) / 1000);
                return match result {
                    Ok(master) => match Vault::open_keyed(l.disk, rt::random_u64(), &master) {
                        Ok(v) => {
                            println!("vaultd: {serial:?} unlocked (the TPM released its key: the startup is as sealed)");
                            (ok(""), Some(v))
                        }
                        Err(e) => (err(req, e), None),
                    },
                    Err(why) => {
                        let msg = match why {
                            keys::Refused::WrongPassphrase => String::from("wrong passphrase (the TPM counts wrong tries)"),
                            keys::Refused::Lockout => String::from("too many wrong passphrases: the TPM is waiting before it accepts more"),
                            keys::Refused::Recovery(reason) => alloc::format!("recovery needed: {reason}"),
                        };
                        println!("vaultd: {msg}");
                        *locked = Some(l);
                        (err_text(req, &msg), None)
                    }
                };
            }
            // A passphrase-only Vault.
            let result = match Vault::<Disk>::check_passphrase(&mut l.disk, &pass) {
                Ok(true) => Vault::open_with(l.disk, rt::random_u64(), Some(&pass)).map_err(|e| alloc::format!("{e:?}")),
                Ok(false) => {
                    *locked = Some(l);
                    Err(String::from("wrong passphrase"))
                }
                Err(e) => Err(alloc::format!("{e:?}")),
            };
            println!("vaultd: key derivation took {} ms", (rt::now_us() - t) / 1000);
            match result {
                Ok(v) => {
                    println!("vaultd: {serial:?} unlocked");
                    (ok(""), Some(v))
                }
                Err(e) => (err_text(req, &e), None),
            }
        }
        msg::RECOVER => {
            let Some(l) = locked.take() else { return (err(req, "not locked"), None) };
            let Some(area) = &l.area else {
                *locked = Some(l);
                return (err_text(req, "this Vault has no recovery key"), None);
            };
            let recovery = r.get(msg::TEXT).unwrap_or(&[]).to_vec();
            let pass = r.get(msg::VALUE).unwrap_or(&[]).to_vec();
            match keys::recover(chip, area, &recovery, &pass) {
                Ok((master, new_area)) => match Vault::open_keyed(l.disk, rt::random_u64(), &master) {
                    Ok(mut v) => {
                        let resealed = match &new_area {
                            Some(a) => v.set_key_area(&a.encode()).is_ok(),
                            None => false,
                        };
                        println!(
                            "vaultd: {serial:?} opened with the recovery key; {}",
                            if resealed { "its key is sealed again, to this machine's startup as it is now" } else { "no TPM here, so it can't be sealed again" }
                        );
                        (ok(""), Some(v))
                    }
                    Err(e) => (err(req, e), None),
                },
                Err(e) => {
                    println!("vaultd: recovery refused: {e}");
                    *locked = Some(l);
                    (err_text(req, &e), None)
                }
            }
        }
        _ => (err_text(req, "the vault is locked"), None),
    }
}

fn err(req: u32, e: impl core::fmt::Debug) -> Vec<u8> {
    Writer::new(msg::ERROR).u32(msg::REQ, req).str(msg::ERROR_TEXT, &alloc::format!("{e:?}")).finish()
}

fn err_text(req: u32, e: &str) -> Vec<u8> {
    Writer::new(msg::ERROR).u32(msg::REQ, req).str(msg::ERROR_TEXT, e).finish()
}

fn props(r: &Reader) -> Vec<(String, String)> {
    msg::Object::read(r).props
}

fn handle(v: &mut Vault<Disk>, data: &[u8]) -> (Vec<u8>, bool) {
    let Some(r) = Reader::new(data) else { return (err(0, "malformed"), false) };
    let req = r.u32(msg::REQ).unwrap_or(0);
    match r.kind {
        msg::INSTALL => {
            let step = r.u8(msg::FLAG).unwrap_or(9);
            let n = if step == 0 { r.u64(msg::COUNT).unwrap_or(0) } else { r.u64(msg::ID).unwrap_or(0) };
            match v.device_mut().install(step, n, r.get(msg::CONTENT).unwrap_or(&[])) {
                Ok(text) => (Writer::new(msg::OK).u32(msg::REQ, req).str(msg::TEXT, &text).finish(), false),
                Err(e) => (err(req, e), false),
            }
        }
        msg::BOOT_GOOD => match v.device_mut().boot_good() {
            Ok(text) => (Writer::new(msg::OK).u32(msg::REQ, req).str(msg::TEXT, &text).finish(), false),
            Err(e) => (err(req, e), false),
        },
        msg::PUT => {
            let change = Change {
                id: r.u64(msg::ID),
                ty: r.string(msg::TYPE),
                props: props(&r),
                content: r.get(msg::CONTENT).unwrap_or(&[]).to_vec(),
                actor: r.string(msg::ACTOR),
                cause: r.string(msg::CAUSE),
                time: rt::unix_time(),
                deleted: r.u8(msg::DELETED).unwrap_or(0) != 0,
            };
            match v.put(change) {
                Ok((id, version)) => (Writer::new(msg::OK).u32(msg::REQ, req).u64(msg::ID, id).u32(msg::VERSION, version).finish(), true),
                Err(e) => (err(req, e), false),
            }
        }
        msg::GET => match v.get(r.u64(msg::ID).unwrap_or(0), r.u32(msg::VERSION)) {
            Ok((m, content)) => {
                let o = to_wire(r.u64(msg::ID).unwrap_or(0), &m, Some(content));
                (o.write(Writer::new(msg::OBJECT).u32(msg::REQ, req)).finish(), false)
            }
            Err(e) => (err(req, e), false),
        },
        msg::QUERY => {
            let mut q = Query {
                ty: r.str(msg::TYPE).map(String::from),
                text: r.str(msg::TEXT).map(String::from),
                order_by: r.str(msg::ORDER).map(String::from),
                desc: r.u8(msg::DESC).unwrap_or(0) != 0,
                limit: r.u32(msg::LIMIT).unwrap_or(200) as usize,
                conds: Vec::new(),
            };
            for (tag, c) in r.fields() {
                if tag == msg::COND && !c.is_empty() {
                    let parts: Vec<String> = c[1..].split(|&b| b == 0).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
                    let key = parts.first().cloned().unwrap_or_default();
                    let val = parts.get(1).cloned().unwrap_or_default();
                    q.conds.push(match c[0] {
                        b'~' => Cond::Contains(key, val),
                        b'[' => Cond::Range {
                            key,
                            lo: Some(val).filter(|s| !s.is_empty()),
                            hi: parts.get(2).cloned().filter(|s| !s.is_empty()),
                        },
                        _ => Cond::Eq(key, val),
                    });
                }
            }
            let mut w = Writer::new(msg::RESULTS).u32(msg::REQ, req);
            for (id, m) in v.query(&q) {
                let item = to_wire(id, m, None).write(Writer::new(msg::OBJECT)).finish();
                w = w.bytes(msg::ITEM, &item);
            }
            (w.finish(), false)
        }
        msg::HISTORY => {
            let id = r.u64(msg::ID).unwrap_or(0);
            let mut w = Writer::new(msg::RESULTS).u32(msg::REQ, req);
            for m in v.history(id) {
                w = w.bytes(msg::ITEM, &to_wire(id, m, None).write(Writer::new(msg::OBJECT)).finish());
            }
            (w.finish(), false)
        }
        msg::REVERT => match v.revert(r.str(msg::CAUSE).unwrap_or(""), r.str(msg::ACTOR).unwrap_or("user"), r.str(msg::NEW_CAUSE).unwrap_or("undo"), rt::unix_time()) {
            Ok(rep) => (
                Writer::new(msg::OK).u32(msg::REQ, req).u32(msg::COUNT, rep.reverted as u32).u32(msg::CONFLICTS, rep.conflicts as u32).finish(),
                true,
            ),
            Err(e) => (err(req, e), false),
        },
        // The broker's requests run the same Store code as the host simulator.
        msg::APPLY => {
            let (Some(cs), Some(e)) = (r.get(msg::CHANGESET).and_then(shell::wire::read_changeset), r.get(msg::ENTRY).and_then(shell::wire::read_entry))
            else {
                return (err(req, "malformed changeset"), false);
            };
            match shell::Store::apply(v, &cs, &e) {
                Ok(n) => (Writer::new(msg::OK).u32(msg::REQ, req).u32(msg::COUNT, n as u32).finish(), false),
                Err(e) => (err_text(req, &e), false),
            }
        }
        msg::UNDO => {
            let (Some(t), Some(e)) = (r.get(msg::TARGET).and_then(shell::wire::read_entry), r.get(msg::ENTRY).and_then(shell::wire::read_entry)) else {
                return (err(req, "malformed undo"), false);
            };
            match shell::Store::revert(v, &t, &e) {
                Ok((n, c)) => (Writer::new(msg::OK).u32(msg::REQ, req).u32(msg::COUNT, n).u32(msg::CONFLICTS, c).finish(), false),
                Err(e) => (err_text(req, &e), false),
            }
        }
        msg::RECORD => match r.get(msg::ENTRY).and_then(shell::wire::read_entry) {
            Some(e) => match shell::Store::record(v, &e) {
                Ok(()) => (Writer::new(msg::OK).u32(msg::REQ, req).finish(), false),
                Err(e) => (err_text(req, &e), false),
            },
            None => (err(req, "malformed entry"), false),
        },
        msg::DIFF => match shell::Store::diff(v, r.str(msg::CAUSE).unwrap_or("")) {
            Ok(diffs) => {
                let mut w = Writer::new(msg::RESULTS).u32(msg::REQ, req);
                for d in &diffs {
                    w = w.bytes(msg::ITEM, &shell::wire::diff(d));
                }
                (w.finish(), false)
            }
            Err(e) => (err_text(req, &e), false),
        },
        msg::JOURNAL => match shell::Store::journal(v) {
            Ok(entries) => {
                let mut w = Writer::new(msg::RESULTS).u32(msg::REQ, req);
                for e in &entries {
                    w = w.bytes(msg::ITEM, &shell::wire::entry(e));
                }
                (w.finish(), false)
            }
            Err(e) => (err_text(req, &e), false),
        },
        msg::LOCK_STATE => (Writer::new(msg::OK).u32(msg::REQ, req).u8(msg::FLAG, 0).finish(), false),
        msg::STATS => {
            let s = v.stats();
            (
                Writer::new(msg::OK)
                    .u32(msg::REQ, req)
                    .u64(msg::OBJECTS, s.objects as u64)
                    .u64(msg::VERSIONS, s.versions as u64)
                    .u64(msg::USED, s.used_bytes)
                    .u64(msg::CAPACITY, s.capacity_bytes)
                    .finish(),
                false,
            )
        }
        _ => (err(req, "unknown request"), false),
    }
}

fn to_wire(id: u64, m: &vault::VersionMeta, content: Option<Vec<u8>>) -> msg::Object {
    msg::Object {
        id,
        version: m.version,
        ty: m.ty.clone(),
        props: m.props.clone(),
        content,
        snippet: m.snippet.clone(),
        actor: m.actor.clone(),
        cause: m.cause.clone(),
        time: m.time,
        deleted: m.deleted,
    }
}
