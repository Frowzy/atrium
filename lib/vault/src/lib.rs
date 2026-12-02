//! Vault v1: Atrium's object store. There is no filesystem: everything the
//! person keeps is a typed, versioned object with provenance.
//!
//! On disk it is an append-only log of checksummed records after a small
//! superblock. Every change (including deletes and undos) is a new version, so
//! nothing is ever overwritten. Records are chained (each carries part of its
//! predecessor's checksum) and grouped by commit records: recovery replays
//! the log up to the last commit and drops everything after it, so a commit
//! (for example one changeset) survives a power cut entirely or not at all.
//!
//! A vault can be encrypted: every version record is sealed with AES-256-GCM
//! (a fresh nonce per record, the record's header as associated data) under
//! a key derived from a passphrase with PBKDF2-HMAC-SHA256. The superblock
//! keeps the salt, the iteration count and a key check, never the key. The
//! index (with snippets) exists only in memory, after unlocking.
//! The in-memory index holds every version's metadata; contents stay on disk.
#![no_std]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use crypto::sha2::Sha256;

pub const SECTOR: usize = 512;
const SUPER_MAGIC: &[u8; 8] = b"ATRVAULT";
const RECORD_MAGIC: &[u8; 4] = b"VREC";
const FORMAT_VERSION: u32 = 3;
const FLAG_ENCRYPTED: u32 = 1;
/// Encrypted with a key the caller supplies (vaultd: a master key it keeps
/// wrapped, e.g. under the passphrase and a TPM-sealed secret), with an
/// opaque key area in sectors 1..LOG_START for the caller's key slots.
const FLAG_KEYED: u32 = 2;
/// Superblock bytes covered by its checksum.
const SB_LEN: usize = 68;
const NONCE: usize = 12;
const TAG: usize = 16;
const LOG_START: u64 = 8;
const HEADER: usize = 48;
const KIND_VERSION: u8 = 1;
const KIND_COMMIT: u8 = 2;
pub const MAX_CONTENT: usize = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    NotFormatted,
    Full,
    NotFound,
    Corrupt,
    TooLarge,
    /// The vault is encrypted: it needs a passphrase to open.
    Locked,
    /// The passphrase does not match.
    WrongKey,
}

/// What is on a disk, before opening it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Unformatted,
    Plain,
    Encrypted,
}

/// Raw storage: 512-byte sectors.
pub trait BlockDevice {
    fn sectors(&self) -> u64;
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error>;
}

pub type Props = Vec<(String, String)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionMeta {
    pub version: u32,
    pub ty: String,
    pub props: Props,
    pub actor: String,
    /// What caused this change, e.g. "ws1/turn7" or "import/usb-1".
    pub cause: String,
    pub time: u64,
    pub deleted: bool,
    pub content_len: u32,
    /// First characters of text content, for search and cards.
    pub snippet: String,
    sector: u64,
    /// Offset of the content in the record's (plaintext) payload.
    content_at: u32,
    /// Stored payload length (larger than the plaintext when encrypted).
    rec_len: u32,
}

impl VersionMeta {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// A change to write.
#[derive(Clone, Debug, Default)]
pub struct Change {
    /// None creates a new object.
    pub id: Option<u64>,
    pub ty: String,
    pub props: Props,
    pub content: Vec<u8>,
    pub actor: String,
    pub cause: String,
    pub time: u64,
    pub deleted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cond {
    Eq(String, String),
    Contains(String, String),
    Range { key: String, lo: Option<String>, hi: Option<String> },
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub ty: Option<String>,
    pub conds: Vec<Cond>,
    /// Case-insensitive search over type, properties and text.
    pub text: Option<String>,
    pub order_by: Option<String>,
    pub desc: bool,
    pub limit: usize,
}

/// See [`Vault::mark`].
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    sector: u64,
    seq: u64,
    chain: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevertReport {
    pub reverted: usize,
    /// Objects changed again after the cause, left alone.
    pub conflicts: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub objects: usize,
    pub versions: usize,
    pub used_bytes: u64,
    pub capacity_bytes: u64,
}

pub struct Vault<D: BlockDevice> {
    dev: D,
    epoch: u64,
    next_sector: u64,
    next_seq: u64,
    /// Low bits of the last record's checksum, stored in the next record.
    chain: u32,
    rng: u64,
    objects: BTreeMap<u64, Vec<VersionMeta>>,
    /// Set for encrypted vaults (after unlocking).
    cipher: Option<crypto::aes::AesGcm>,
    /// Nonces: a per-session random prefix and a counter.
    nonce_prefix: u64,
    nonce_ctr: u32,
}

fn checksum(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finish()[..16].try_into().unwrap()
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let s = self.b.get(self.i..self.i + n).ok_or(Error::Corrupt)?;
        self.i += n;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<String, Error> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| Error::Corrupt)
    }
}

fn snippet(content: &[u8]) -> String {
    match core::str::from_utf8(&content[..content.len().min(1024)]) {
        Ok(s) => s.chars().take(280).collect(),
        Err(e) => core::str::from_utf8(&content[..e.valid_up_to()]).unwrap_or("").chars().take(280).collect(),
    }
}

/// Numbers compare numerically (to 6 decimals), everything else as text.
fn as_number(s: &str) -> Option<i128> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v: i128 = int.parse().ok()?;
    let mut digits = 0;
    for c in frac.bytes().take(6) {
        v = v * 10 + (c - b'0') as i128;
        digits += 1;
    }
    for _ in digits..6 {
        v *= 10;
    }
    Some(if neg { -v } else { v })
}

fn compare(a: &str, b: &str) -> core::cmp::Ordering {
    match (as_number(a), as_number(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h: Vec<char> = haystack.chars().flat_map(char::to_lowercase).collect();
    let n: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    h.windows(n.len()).any(|w| w == n.as_slice())
}

impl<D: BlockDevice> Vault<D> {
    fn empty(dev: D, epoch: u64, rng: u64, cipher: Option<crypto::aes::AesGcm>) -> Self {
        Vault {
            dev,
            epoch,
            next_sector: LOG_START,
            next_seq: 1,
            chain: 0,
            rng,
            objects: BTreeMap::new(),
            cipher,
            nonce_prefix: rng.rotate_left(17) ^ 0xA7A7_5EA1_0000_0001,
            nonce_ctr: 0,
        }
    }

    fn write_superblock(dev: &mut D, epoch: u64, now: u64, crypt: Option<([u8; 16], u32, [u8; 16])>) -> Result<(), Error> {
        let mut sb = [0u8; SECTOR];
        sb[0..8].copy_from_slice(SUPER_MAGIC);
        sb[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        if let Some((salt, iters, check)) = crypt {
            let flags = if iters == 0 { FLAG_ENCRYPTED | FLAG_KEYED } else { FLAG_ENCRYPTED };
            sb[12..16].copy_from_slice(&flags.to_le_bytes());
            sb[32..48].copy_from_slice(&salt);
            sb[48..52].copy_from_slice(&iters.to_le_bytes());
            sb[52..68].copy_from_slice(&check);
        }
        sb[16..24].copy_from_slice(&epoch.to_le_bytes());
        sb[24..32].copy_from_slice(&now.to_le_bytes());
        let c = checksum(&[&sb[0..SB_LEN]]);
        sb[SB_LEN..SB_LEN + 16].copy_from_slice(&c);
        dev.write(0, &sb)?;
        dev.flush()
    }

    /// The key for a passphrase, and its check value (stored in the superblock).
    fn derive(passphrase: &[u8], salt: &[u8; 16], iters: u32) -> (crypto::aes::AesGcm, [u8; 16]) {
        let key = crypto::pbkdf2_sha256(passphrase, salt, iters);
        let check = crypto::hmac(crypto::HashAlg::Sha256, &key, &[b"atrium vault key check"]);
        (crypto::aes::AesGcm::new(&key).unwrap(), check[..16].try_into().unwrap())
    }

    fn key_check(key: &[u8; 32]) -> [u8; 16] {
        crypto::hmac(crypto::HashAlg::Sha256, key, &[b"atrium vault key check"])[..16].try_into().unwrap()
    }

    /// Formats a vault encrypted with `key`, keeping `key_area` (at most
    /// 3.5 KiB) for the caller.
    pub fn format_keyed(mut dev: D, seed: u64, now: u64, key: &[u8; 32], key_area: &[u8]) -> Result<Self, Error> {
        let epoch = seed | 1;
        Self::write_key_area(&mut dev, key_area)?;
        Self::write_superblock(&mut dev, epoch, now, Some(([0; 16], 0, Self::key_check(key))))?;
        Ok(Self::empty(dev, epoch, seed ^ 0x9E37_79B9_7F4A_7C15, Some(crypto::aes::AesGcm::new(key).unwrap())))
    }

    fn write_key_area(dev: &mut D, area: &[u8]) -> Result<(), Error> {
        let max = (LOG_START as usize - 1) * SECTOR;
        if area.len() + 4 > max {
            return Err(Error::TooLarge);
        }
        let mut buf = alloc::vec![0u8; max];
        buf[..4].copy_from_slice(&(area.len() as u32).to_le_bytes());
        buf[4..4 + area.len()].copy_from_slice(area);
        dev.write(1, &buf)?;
        dev.flush()
    }

    /// The key area of a keyed vault (None for other kinds).
    pub fn key_area(dev: &mut D) -> Result<Option<alloc::vec::Vec<u8>>, Error> {
        let Some(sb) = Self::read_superblock(dev)? else { return Ok(None) };
        if u32::from_le_bytes(sb[12..16].try_into().unwrap()) & FLAG_KEYED == 0 {
            return Ok(None);
        }
        let mut buf = alloc::vec![0u8; (LOG_START as usize - 1) * SECTOR];
        dev.read(1, &mut buf)?;
        let n = (u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize).min(buf.len() - 4);
        Ok(Some(buf[4..4 + n].to_vec()))
    }

    /// Replaces the key area (re-wrapped keys) of an open keyed vault.
    pub fn set_key_area(&mut self, area: &[u8]) -> Result<(), Error> {
        Self::write_key_area(&mut self.dev, area)
    }

    /// Opens a keyed vault with its key.
    pub fn open_keyed(mut dev: D, seed: u64, key: &[u8; 32]) -> Result<Self, Error> {
        let sb = Self::read_superblock(&mut dev)?.ok_or(Error::NotFormatted)?;
        if u32::from_le_bytes(sb[12..16].try_into().unwrap()) & FLAG_KEYED == 0 {
            return Err(Error::Locked);
        }
        if !crypto::ct_eq(&Self::key_check(key), &sb[52..68]) {
            return Err(Error::WrongKey);
        }
        let epoch = u64::from_le_bytes(sb[16..24].try_into().unwrap());
        let mut v = Self::empty(dev, epoch, seed | 1, Some(crypto::aes::AesGcm::new(key).unwrap()));
        v.replay()?;
        Ok(v)
    }

    /// Writes a fresh superblock (a new epoch invalidates any old log).
    pub fn format(mut dev: D, seed: u64, now: u64) -> Result<Self, Error> {
        let epoch = seed | 1;
        Self::write_superblock(&mut dev, epoch, now, None)?;
        Ok(Self::empty(dev, epoch, seed ^ 0x9E37_79B9_7F4A_7C15, None))
    }

    /// Formats an encrypted vault. `seed` must be random: it also makes the salt.
    pub fn format_encrypted(mut dev: D, seed: u64, now: u64, passphrase: &[u8], iterations: u32) -> Result<Self, Error> {
        let epoch = seed | 1;
        let salt: [u8; 16] = crypto::sha2::Sha256::digest(&[&seed.to_le_bytes()[..], &now.to_le_bytes(), b"salt"].concat())[..16].try_into().unwrap();
        let (cipher, check) = Self::derive(passphrase, &salt, iterations);
        Self::write_superblock(&mut dev, epoch, now, Some((salt, iterations, check)))?;
        Ok(Self::empty(dev, epoch, seed ^ 0x9E37_79B9_7F4A_7C15, Some(cipher)))
    }

    fn read_superblock(dev: &mut D) -> Result<Option<[u8; SECTOR]>, Error> {
        let mut sb = [0u8; SECTOR];
        dev.read(0, &mut sb)?;
        let ok = &sb[0..8] == SUPER_MAGIC
            && checksum(&[&sb[0..SB_LEN]]) == sb[SB_LEN..SB_LEN + 16]
            && u32::from_le_bytes(sb[8..12].try_into().unwrap()) == FORMAT_VERSION;
        Ok(ok.then_some(sb))
    }

    /// What is on `dev`: nothing (or another format), a plain vault, or an encrypted one.
    pub fn inspect(dev: &mut D) -> Result<Kind, Error> {
        Ok(match Self::read_superblock(dev)? {
            None => Kind::Unformatted,
            Some(sb) if u32::from_le_bytes(sb[12..16].try_into().unwrap()) & FLAG_ENCRYPTED != 0 => Kind::Encrypted,
            Some(_) => Kind::Plain,
        })
    }

    /// Opens the vault on `dev`, formatting the disk first if it has none.
    /// Returns whether it was formatted.
    pub fn open_or_format(mut dev: D, seed: u64, now: u64) -> Result<(Self, bool), Error> {
        if Self::read_superblock(&mut dev)?.is_some() {
            Ok((Self::open(dev, seed)?, false))
        } else {
            Ok((Self::format(dev, seed, now)?, true))
        }
    }

    /// Opens an existing plain vault, replaying its log.
    pub fn open(dev: D, seed: u64) -> Result<Self, Error> {
        Self::open_with(dev, seed, None)
    }

    /// Opens an existing vault; encrypted ones need their passphrase.
    pub fn open_with(mut dev: D, seed: u64, passphrase: Option<&[u8]>) -> Result<Self, Error> {
        let sb = Self::read_superblock(&mut dev)?.ok_or(Error::NotFormatted)?;
        let epoch = u64::from_le_bytes(sb[16..24].try_into().unwrap());
        let cipher = if u32::from_le_bytes(sb[12..16].try_into().unwrap()) & FLAG_ENCRYPTED != 0 {
            let pass = passphrase.ok_or(Error::Locked)?;
            let salt: [u8; 16] = sb[32..48].try_into().unwrap();
            let iters = u32::from_le_bytes(sb[48..52].try_into().unwrap());
            let (cipher, check) = Self::derive(pass, &salt, iters);
            if !crypto::ct_eq(&check, &sb[52..68]) {
                return Err(Error::WrongKey);
            }
            Some(cipher)
        } else {
            None
        };
        let mut v = Self::empty(dev, epoch, seed | 1, cipher);
        v.replay()?;
        Ok(v)
    }

    /// Whether `passphrase` opens the encrypted vault on `dev` (slow: KDF).
    pub fn check_passphrase(dev: &mut D, passphrase: &[u8]) -> Result<bool, Error> {
        let sb = Self::read_superblock(dev)?.ok_or(Error::NotFormatted)?;
        let salt: [u8; 16] = sb[32..48].try_into().unwrap();
        let iters = u32::from_le_bytes(sb[48..52].try_into().unwrap());
        let (_, check) = Self::derive(passphrase, &salt, iters);
        Ok(crypto::ct_eq(&check, &sb[52..68]))
    }

    pub fn is_encrypted(&self) -> bool {
        self.cipher.is_some()
    }

    fn replay(&mut self) -> Result<(), Error> {
        let total = self.dev.sectors();
        let mut first = [0u8; SECTOR];
        // Versions since the last commit record, and where that commit ended.
        let mut pending: Vec<(u64, VersionMeta)> = Vec::new();
        let (mut sector, mut seq, mut chain) = (self.next_sector, self.next_seq, self.chain);
        while sector < total {
            self.dev.read(sector, &mut first)?;
            if &first[0..4] != RECORD_MAGIC
                || u64::from_le_bytes(first[4..12].try_into().unwrap()) != self.epoch
                || u64::from_le_bytes(first[12..20].try_into().unwrap()) != seq
                || u32::from_le_bytes(first[28..32].try_into().unwrap()) != chain
            {
                break;
            }
            let len = u32::from_le_bytes(first[24..28].try_into().unwrap()) as usize;
            if len > MAX_CONTENT + 64 * 1024 {
                break;
            }
            let sectors = (HEADER + len).div_ceil(SECTOR) as u64;
            if sector + sectors > total {
                break;
            }
            let mut rec = vec![0u8; sectors as usize * SECTOR];
            self.dev.read(sector, &mut rec)?;
            let payload = &rec[HEADER..HEADER + len];
            if checksum(&[&rec[0..32], payload]) != rec[32..48] {
                break; // torn write: the log ends here
            }
            chain = u32::from_le_bytes(rec[32..36].try_into().unwrap());
            sector += sectors;
            seq += 1;
            match rec[20] {
                KIND_VERSION => {
                    let plain = match self.open_payload(&rec[0..32], payload) {
                        Some(p) => p,
                        None => break, // not ours, or tampered with: the log ends here
                    };
                    let (id, mut meta) = Self::decode(&plain, sector - sectors)?;
                    meta.rec_len = len as u32;
                    pending.push((id, meta));
                }
                KIND_COMMIT => {
                    for (id, meta) in pending.drain(..) {
                        self.objects.entry(id).or_default().push(meta);
                    }
                    (self.next_sector, self.next_seq, self.chain) = (sector, seq, chain);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn decode(p: &[u8], sector: u64) -> Result<(u64, VersionMeta), Error> {
        let mut c = Cursor { b: p, i: 0 };
        let id = c.u64()?;
        let version = c.u32()?;
        let time = c.u64()?;
        let deleted = c.take(1)?[0] != 0;
        let ty = c.string()?;
        let actor = c.string()?;
        let cause = c.string()?;
        let n = c.u32()? as usize;
        let mut props = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let k = c.string()?;
            let v = c.string()?;
            props.push((k, v));
        }
        let content_len = c.u32()?;
        let content_at = c.i as u32;
        let content = c.take(content_len as usize)?;
        Ok((
            id,
            VersionMeta {
                version,
                ty,
                props,
                actor,
                cause,
                time,
                deleted,
                content_len,
                snippet: snippet(content),
                sector,
                content_at,
                rec_len: p.len() as u32,
            },
        ))
    }

    /// The plaintext of a stored version payload (decrypting if encrypted).
    fn open_payload(&self, header: &[u8], stored: &[u8]) -> Option<Vec<u8>> {
        match &self.cipher {
            None => Some(stored.to_vec()),
            Some(c) => {
                if stored.len() < NONCE + TAG {
                    return None;
                }
                let nonce: [u8; NONCE] = stored[..NONCE].try_into().ok()?;
                let mut data = stored[NONCE..].to_vec();
                c.open(&nonce, header, &mut data).then_some(data)
            }
        }
    }

    fn new_id(&mut self) -> u64 {
        loop {
            let mut x = self.rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.rng = x;
            let id = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16; // 48-bit ids read well
            if id != 0 && !self.objects.contains_key(&id) {
                return id;
            }
        }
    }

    /// Appends a new version. Durable after [`Vault::commit`].
    pub fn put(&mut self, change: Change) -> Result<(u64, u32), Error> {
        if change.content.len() > MAX_CONTENT {
            return Err(Error::TooLarge);
        }
        let id = match change.id {
            Some(id) => {
                if !self.objects.contains_key(&id) {
                    return Err(Error::NotFound);
                }
                id
            }
            None => self.new_id(),
        };
        let version = self.objects.get(&id).map_or(1, |v| v.last().map_or(1, |m| m.version + 1));

        let mut p = Vec::with_capacity(128 + change.content.len());
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&version.to_le_bytes());
        p.extend_from_slice(&change.time.to_le_bytes());
        p.push(change.deleted as u8);
        put_str(&mut p, &change.ty);
        put_str(&mut p, &change.actor);
        put_str(&mut p, &change.cause);
        p.extend_from_slice(&(change.props.len() as u32).to_le_bytes());
        for (k, v) in &change.props {
            put_str(&mut p, k);
            put_str(&mut p, v);
        }
        p.extend_from_slice(&(change.content.len() as u32).to_le_bytes());
        let content_at = p.len() as u32;
        p.extend_from_slice(&change.content);

        let (sector, rec_len) = self.append(KIND_VERSION, &p)?;
        let meta = VersionMeta {
            version,
            ty: change.ty,
            props: change.props,
            actor: change.actor,
            cause: change.cause,
            time: change.time,
            deleted: change.deleted,
            content_len: change.content.len() as u32,
            snippet: snippet(&change.content),
            sector,
            content_at,
            rec_len,
        };
        self.objects.entry(id).or_default().push(meta);
        Ok((id, version))
    }

    /// Writes one record at the end of the log; returns its first sector and
    /// stored payload length. Version records are sealed when encrypted.
    fn append(&mut self, kind: u8, p: &[u8]) -> Result<(u64, u32), Error> {
        let sealed = kind == KIND_VERSION && self.cipher.is_some();
        let stored_len = p.len() + if sealed { NONCE + TAG } else { 0 };
        let sectors = (HEADER + stored_len).div_ceil(SECTOR) as u64;
        if self.next_sector + sectors > self.dev.sectors() {
            return Err(Error::Full);
        }
        let mut rec = vec![0u8; sectors as usize * SECTOR];
        rec[0..4].copy_from_slice(RECORD_MAGIC);
        rec[4..12].copy_from_slice(&self.epoch.to_le_bytes());
        rec[12..20].copy_from_slice(&self.next_seq.to_le_bytes());
        rec[20] = kind;
        rec[24..28].copy_from_slice(&(stored_len as u32).to_le_bytes());
        rec[28..32].copy_from_slice(&self.chain.to_le_bytes());
        if sealed {
            // A nonce is never reused under one key: a random per-session
            // prefix and a counter.
            self.nonce_ctr += 1;
            let mut nonce = [0u8; NONCE];
            nonce[..8].copy_from_slice(&self.nonce_prefix.to_le_bytes());
            nonce[8..].copy_from_slice(&self.nonce_ctr.to_le_bytes());
            let mut data = p.to_vec();
            self.cipher.as_ref().unwrap().seal(&nonce, &rec[0..32], &mut data);
            rec[HEADER..HEADER + NONCE].copy_from_slice(&nonce);
            rec[HEADER + NONCE..HEADER + stored_len].copy_from_slice(&data);
        } else {
            rec[HEADER..HEADER + p.len()].copy_from_slice(p);
        }
        let c = checksum(&[&rec[0..32], &rec[HEADER..HEADER + stored_len]]);
        rec[32..48].copy_from_slice(&c);
        self.dev.write(self.next_sector, &rec)?;
        let at = self.next_sector;
        self.chain = u32::from_le_bytes(c[0..4].try_into().unwrap());
        self.next_sector += sectors;
        self.next_seq += 1;
        Ok((at, stored_len as u32))
    }

    /// A point to roll back to if a multi-object change fails half-way.
    pub fn mark(&self) -> Mark {
        Mark { sector: self.next_sector, seq: self.next_seq, chain: self.chain }
    }

    /// Forgets every version written since `mark` (none of them was
    /// committed, so the disk needs no cleanup: the next write overwrites them).
    pub fn rollback(&mut self, mark: Mark) {
        for versions in self.objects.values_mut() {
            versions.retain(|m| m.sector < mark.sector);
        }
        self.objects.retain(|_, v| !v.is_empty());
        (self.next_sector, self.next_seq, self.chain) = (mark.sector, mark.seq, mark.chain);
    }

    /// Makes everything written so far durable.
    /// Makes everything written so far durable, as one atomic unit.
    pub fn commit(&mut self) -> Result<(), Error> {
        self.append(KIND_COMMIT, &[])?;
        self.dev.flush()
    }

    /// The latest version (or a given one) with its content.
    pub fn get(&mut self, id: u64, version: Option<u32>) -> Result<(VersionMeta, Vec<u8>), Error> {
        let versions = self.objects.get(&id).ok_or(Error::NotFound)?;
        let meta = match version {
            Some(v) => versions.iter().find(|m| m.version == v).ok_or(Error::NotFound)?,
            None => versions.last().ok_or(Error::NotFound)?,
        }
        .clone();
        let total = HEADER + meta.rec_len as usize;
        let mut rec = vec![0u8; total.div_ceil(SECTOR) * SECTOR];
        self.dev.read(meta.sector, &mut rec)?;
        let plain = self.open_payload(&rec[0..32], &rec[HEADER..total]).ok_or(Error::Corrupt)?;
        let (start, end) = (meta.content_at as usize, meta.content_at as usize + meta.content_len as usize);
        let content = plain.get(start..end).ok_or(Error::Corrupt)?.to_vec();
        Ok((meta, content))
    }

    pub fn latest(&self, id: u64) -> Option<&VersionMeta> {
        self.objects.get(&id)?.last()
    }

    pub fn history(&self, id: u64) -> &[VersionMeta] {
        self.objects.get(&id).map_or(&[], |v| v.as_slice())
    }

    fn matches(m: &VersionMeta, q: &Query) -> bool {
        if m.deleted || q.ty.as_ref().is_some_and(|t| *t != m.ty) {
            return false;
        }
        for c in &q.conds {
            let ok = match c {
                Cond::Eq(k, v) => m.prop(k) == Some(v.as_str()),
                Cond::Contains(k, v) => m.prop(k).is_some_and(|p| contains_ci(p, v)),
                Cond::Range { key, lo, hi } => m.prop(key).is_some_and(|p| {
                    lo.as_ref().is_none_or(|l| compare(p, l).is_ge()) && hi.as_ref().is_none_or(|h| compare(p, h).is_le())
                }),
            };
            if !ok {
                return false;
            }
        }
        match &q.text {
            None => true,
            Some(t) => {
                contains_ci(&m.ty, t) || contains_ci(&m.snippet, t) || m.props.iter().any(|(_, v)| contains_ci(v, t))
            }
        }
    }

    /// Latest live versions matching the query.
    pub fn query(&self, q: &Query) -> Vec<(u64, &VersionMeta)> {
        let mut hits: Vec<(u64, &VersionMeta)> = self
            .objects
            .iter()
            .filter_map(|(id, v)| v.last().map(|m| (*id, m)))
            .filter(|(_, m)| Self::matches(m, q))
            .collect();
        if let Some(key) = &q.order_by {
            hits.sort_by(|a, b| {
                let o = compare(a.1.prop(key).unwrap_or(""), b.1.prop(key).unwrap_or(""));
                if q.desc { o.reverse() } else { o }
            });
        }
        if q.limit > 0 {
            hits.truncate(q.limit);
        }
        hits
    }

    /// Every (object, version) written by a cause.
    pub fn changes_by(&self, cause: &str) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        for (id, versions) in &self.objects {
            for m in versions.iter().filter(|m| m.cause == cause) {
                out.push((*id, m.version));
            }
        }
        out
    }

    /// Undoes everything `cause` did: objects it created are deleted, objects
    /// it changed get their earlier state back. Objects changed again since
    /// are left alone and reported as conflicts. The undo is itself a cause,
    /// so it can be undone too.
    pub fn revert(&mut self, cause: &str, actor: &str, new_cause: &str, time: u64) -> Result<RevertReport, Error> {
        let mark = self.mark();
        let out = self.revert_inner(cause, actor, new_cause, time);
        if out.is_err() {
            self.rollback(mark);
        }
        out
    }

    fn revert_inner(&mut self, cause: &str, actor: &str, new_cause: &str, time: u64) -> Result<RevertReport, Error> {
        let mut report = RevertReport::default();
        let ids: Vec<u64> = self.objects.iter().filter(|(_, v)| v.iter().any(|m| m.cause == cause)).map(|(id, _)| *id).collect();
        for id in ids {
            let versions = &self.objects[&id];
            if versions.last().is_none_or(|m| m.cause != cause) && !self.unchanged_since(id, cause)? {
                report.conflicts += 1;
                continue;
            }
            let versions = &self.objects[&id];
            let first = versions.iter().position(|m| m.cause == cause).unwrap();
            let change = if first == 0 {
                let latest = versions.last().unwrap();
                Change {
                    id: Some(id),
                    ty: latest.ty.clone(),
                    props: latest.props.clone(),
                    content: Vec::new(),
                    actor: actor.into(),
                    cause: new_cause.into(),
                    time,
                    deleted: true,
                }
            } else {
                let before = versions[first - 1].version;
                let (meta, content) = self.get(id, Some(before))?;
                Change {
                    id: Some(id),
                    ty: meta.ty,
                    props: meta.props,
                    content,
                    actor: actor.into(),
                    cause: new_cause.into(),
                    time,
                    deleted: meta.deleted,
                }
            };
            self.put(change)?;
            report.reverted += 1;
        }
        // The caller commits (so a revert and its journal record are one unit).
        Ok(report)
    }

    /// True if the object's current state equals the state `cause` left it
    /// in: later changes cancelled out (e.g. a delete that was undone), so
    /// reverting `cause` clobbers nobody's work.
    fn unchanged_since(&mut self, id: u64, cause: &str) -> Result<bool, Error> {
        let versions = &self.objects[&id];
        let at = versions.iter().rposition(|m| m.cause == cause).unwrap();
        let (then, now) = (&versions[at], versions.last().unwrap());
        if then.ty != now.ty || then.props != now.props || then.deleted != now.deleted || then.content_len != now.content_len {
            return Ok(false);
        }
        let (then_v, now_v) = (then.version, now.version);
        Ok(self.get(id, Some(then_v))?.1 == self.get(id, Some(now_v))?.1)
    }

    pub fn stats(&self) -> Stats {
        Stats {
            objects: self.objects.values().filter(|v| v.last().is_some_and(|m| !m.deleted)).count(),
            versions: self.objects.values().map(Vec::len).sum(),
            used_bytes: self.next_sector * SECTOR as u64,
            capacity_bytes: self.dev.sectors() * SECTOR as u64,
        }
    }

    /// The device underneath (for its owner's other duties, such as the
    /// boot control block next to the Vault's partition).
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_device(self) -> D {
        self.dev
    }
}

#[cfg(test)]
mod tests;
