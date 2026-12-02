//! The Vault's keys with a TPM. The Vault is encrypted with a random
//! master key, kept wrapped twice in its key area:
//! - under the passphrase *and* a secret sealed in the TPM, which releases
//!   it only if the firmware and Ignition measured the same as when it was
//!   sealed (PCRs 0, 2, 4, 7) and only with an authorization value derived
//!   from the passphrase, so the TPM counts and limits wrong guesses;
//! - under a random recovery key the person writes down, for when the
//!   machine's startup changes (a firmware update, another boot loader,
//!   another computer). After a recovery the person chooses a passphrase
//!   again and the secret is sealed to the startup as it now is.
//!
//! Nothing stored here lets anyone test a passphrase without the TPM.

use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use crypto::HashAlg;
use tpm::{Sealed, Tpm, Transport};

pub const PCRS: [u8; 4] = [0, 2, 4, 7];
const MAGIC: &[u8; 8] = b"ATRKEYS1";
const KDF_ITERATIONS: u32 = 100_000;
const SLOT: usize = 12 + 32 + 16;

/// The TPM's Command Response Buffer interface (TCG PC Client Platform
/// TPM Profile, CRB): locality 0, in one mapped page.
pub struct Crb {
    pub base: *mut u8,
    pub phys: u64,
}

impl Crb {
    fn r(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.base.add(off) as *const u32) }
    }
    fn w(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.base.add(off) as *mut u32, v) }
    }
    fn wait(&self, mut done: impl FnMut(&Self) -> bool) -> bool {
        let start = rt::now_us();
        while !done(self) {
            if rt::now_us() - start > 5_000_000 {
                return false;
            }
            rt::yield_now();
        }
        true
    }
}

const LOC_CTRL: usize = 0x08;
const LOC_STS: usize = 0x0C;
const CTRL_REQ: usize = 0x40;
const CTRL_START: usize = 0x4C;
const CMD_SIZE: usize = 0x58;
const CMD_LADDR: usize = 0x5C;
const RSP_SIZE: usize = 0x64;
const RSP_ADDR: usize = 0x68;

impl Transport for Crb {
    fn exchange(&mut self, cmd: &[u8]) -> tpm::Result<Vec<u8>> {
        self.w(LOC_CTRL, 1); // request locality 0
        if !self.wait(|c| c.r(LOC_STS) & 1 != 0) {
            return Err(tpm::Error::Io);
        }
        self.w(CTRL_REQ, 1); // cmdReady
        if !self.wait(|c| c.r(CTRL_REQ) & 1 == 0) {
            return Err(tpm::Error::Io);
        }
        let cmd_off = (self.r(CMD_LADDR) as u64).wrapping_sub(self.phys) as usize;
        let rsp_off = ((self.r(RSP_ADDR) as u64) | (self.r(RSP_ADDR + 4) as u64) << 32).wrapping_sub(self.phys) as usize;
        let (cmd_max, rsp_max) = (self.r(CMD_SIZE) as usize, self.r(RSP_SIZE) as usize);
        if cmd.len() > cmd_max || cmd_off + cmd_max > 4096 || rsp_off + rsp_max > 4096 {
            return Err(tpm::Error::Io);
        }
        for (i, b) in cmd.iter().enumerate() {
            unsafe { write_volatile(self.base.add(cmd_off + i), *b) };
        }
        self.w(CTRL_START, 1);
        if !self.wait(|c| c.r(CTRL_START) & 1 == 0) {
            return Err(tpm::Error::Io);
        }
        let byte = |i: usize| unsafe { read_volatile(self.base.add(rsp_off + i)) };
        let size = u32::from_be_bytes([byte(2), byte(3), byte(4), byte(5)]) as usize;
        let out: Vec<u8> = (0..size.min(rsp_max)).map(byte).collect();
        self.w(CTRL_REQ, 2); // goIdle
        self.w(LOC_CTRL, 2); // relinquish
        Ok(out)
    }
}

/// What the key area holds.
pub struct KeyArea {
    salt: [u8; 16],
    iters: u32,
    sealed: Sealed,
    slot_pass: [u8; SLOT],
    slot_recovery: [u8; SLOT],
}

impl KeyArea {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(MAGIC);
        let mask: u32 = PCRS.iter().map(|p| 1u32 << p).sum();
        v.extend_from_slice(&mask.to_le_bytes());
        v.extend_from_slice(&self.salt);
        v.extend_from_slice(&self.iters.to_le_bytes());
        let s = self.sealed.to_bytes();
        v.extend_from_slice(&(s.len() as u16).to_le_bytes());
        v.extend_from_slice(&s);
        v.extend_from_slice(&self.slot_pass);
        v.extend_from_slice(&self.slot_recovery);
        v
    }

    pub fn decode(b: &[u8]) -> Option<KeyArea> {
        if b.len() < 34 || &b[0..8] != MAGIC {
            return None;
        }
        let salt = b[12..28].try_into().ok()?;
        let iters = u32::from_le_bytes(b[28..32].try_into().ok()?);
        let n = u16::from_le_bytes(b[32..34].try_into().ok()?) as usize;
        let sealed = Sealed::from_bytes(b.get(34..34 + n)?)?;
        let at = 34 + n;
        Some(KeyArea {
            salt,
            iters,
            sealed,
            slot_pass: b.get(at..at + SLOT)?.try_into().ok()?,
            slot_recovery: b.get(at + SLOT..at + 2 * SLOT)?.try_into().ok()?,
        })
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rt::fill_random(&mut b);
    b
}

fn pass_key(pass: &[u8], salt: &[u8; 16], iters: u32) -> [u8; 32] {
    crypto::pbkdf2_sha256(pass, salt, iters)
}

/// The sealed object's authorization value: derived from the passphrase.
fn tpm_auth(pk: &[u8; 32]) -> [u8; 32] {
    crypto::sha2::Sha256::digest(&[&b"atrium tpm auth"[..], pk].concat())
}

fn slot_key(label: &[u8], ikm: &[u8]) -> [u8; 32] {
    let prk = crypto::hkdf_extract(HashAlg::Sha256, label, ikm);
    crypto::hkdf_expand(HashAlg::Sha256, &prk, b"atrium master key", 32).try_into().unwrap()
}

fn wrap(key: &[u8; 32], master: &[u8; 32]) -> [u8; SLOT] {
    let nonce: [u8; 12] = random();
    let mut data = master.to_vec();
    crypto::aes::AesGcm::new(key).unwrap().seal(&nonce, b"atrium master key", &mut data);
    let mut out = [0u8; SLOT];
    out[..12].copy_from_slice(&nonce);
    out[12..].copy_from_slice(&data);
    out
}

fn unwrap(key: &[u8; 32], slot: &[u8; SLOT]) -> Option<[u8; 32]> {
    let nonce: [u8; 12] = slot[..12].try_into().unwrap();
    let mut data = slot[12..].to_vec();
    if !crypto::aes::AesGcm::new(key).unwrap().open(&nonce, b"atrium master key", &mut data) {
        return None;
    }
    data[..32].try_into().ok()
}

/// "ABCD-EF01-…": 16 random bytes as eight groups of hex.
pub fn recovery_text(r: &[u8; 16]) -> String {
    let hex = crypto::hex(r).to_uppercase();
    hex.as_bytes().chunks(4).map(|c| core::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
}

fn parse_recovery(text: &[u8]) -> Option<[u8; 16]> {
    let hex: String = text.iter().map(|b| *b as char).filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 32 {
        return None;
    }
    crypto::unhex(&hex).try_into().ok()
}

/// Seals a fresh secret and wraps `master` under it and the passphrase.
fn seal_slot<T: Transport>(tpm: &mut Tpm<T>, pass: &[u8], salt: &[u8; 16], master: &[u8; 32]) -> Result<(Sealed, [u8; SLOT]), String> {
    let pk = pass_key(pass, salt, KDF_ITERATIONS);
    let secret: [u8; 32] = random();
    let sealed = tpm.seal_to_pcrs(&secret, &tpm_auth(&pk), &PCRS).map_err(|e| alloc::format!("the TPM wouldn't seal: {e:?}"))?;
    let ikm = [&pk[..], &secret[..]].concat();
    Ok((sealed, wrap(&slot_key(b"atrium slot passphrase", &ikm), master)))
}

/// A new vault's keys: the master key, the key area, and the recovery key
/// to show the person (once).
pub fn create<T: Transport>(tpm: &mut Tpm<T>, pass: &[u8]) -> Result<([u8; 32], KeyArea, String), String> {
    let master: [u8; 32] = random();
    let salt: [u8; 16] = random();
    let recovery: [u8; 16] = random();
    let (sealed, slot_pass) = seal_slot(tpm, pass, &salt, &master)?;
    let slot_recovery = wrap(&slot_key(b"atrium slot recovery", &recovery), &master);
    Ok((master, KeyArea { salt, iters: KDF_ITERATIONS, sealed, slot_pass, slot_recovery }, recovery_text(&recovery)))
}

pub enum Refused {
    WrongPassphrase,
    Lockout,
    /// The TPM won't release the secret: the startup changed (or it's
    /// another machine). The recovery key is needed.
    Recovery(String),
}

pub fn unlock<T: Transport>(tpm: Option<&mut Tpm<T>>, area: &KeyArea, pass: &[u8]) -> Result<[u8; 32], Refused> {
    let Some(tpm) = tpm else { return Err(Refused::Recovery(String::from("this machine has no TPM"))) };
    let pk = pass_key(pass, &area.salt, area.iters);
    match tpm.unseal_with_pcrs(&area.sealed, &tpm_auth(&pk), &PCRS) {
        Ok(secret) => {
            let ikm = [&pk[..], &secret[..]].concat();
            unwrap(&slot_key(b"atrium slot passphrase", &ikm), &area.slot_pass).ok_or(Refused::WrongPassphrase)
        }
        Err(e) if e.is_auth_fail() => Err(Refused::WrongPassphrase),
        Err(e) if e.is_lockout() => Err(Refused::Lockout),
        Err(e) if e.is_policy_fail() => Err(Refused::Recovery(String::from("this machine's startup has changed since the Vault was sealed"))),
        Err(e) => Err(Refused::Recovery(alloc::format!("the TPM won't release the Vault's key here ({e:?})"))),
    }
}

/// The recovery key opens the master key; then the secret is sealed again,
/// to the startup as it is now, under the passphrase the person chose.
pub fn recover<T: Transport>(tpm: Option<&mut Tpm<T>>, area: &KeyArea, recovery: &[u8], new_pass: &[u8]) -> Result<([u8; 32], Option<KeyArea>), String> {
    let r = parse_recovery(recovery).ok_or("a recovery key is 32 letters and digits (0-9, A-F)")?;
    let master = unwrap(&slot_key(b"atrium slot recovery", &r), &area.slot_recovery).ok_or("that isn't this Vault's recovery key")?;
    let Some(tpm) = tpm else { return Ok((master, None)) };
    let salt: [u8; 16] = random();
    let (sealed, slot_pass) = seal_slot(tpm, new_pass, &salt, &master)?;
    Ok((master, Some(KeyArea { salt, iters: KDF_ITERATIONS, sealed, slot_pass, slot_recovery: area.slot_recovery })))
}
