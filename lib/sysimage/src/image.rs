//! A system image: one 512-byte signed header, then the payload (Keel's
//! ELF and the boot bundle). The header carries the payload's SHA-256 and
//! is signed with Ed25519, so checking it means one signature and one hash.

pub const MAGIC: [u8; 8] = *b"ATRIMG01";
pub const HEADER: usize = 512;
const SIGNED: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotAnImage,
    BadSignature,
    BadHash,
    OutOfRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kernel: (u64, u64),
    pub bundle: (u64, u64),
    pub payload_len: u64,
    pub payload_hash: [u8; 32],
    /// "2026.12.2" and the like, NUL-padded.
    pub version: [u8; 32],
    /// The first 8 bytes of SHA-256(public key).
    pub key_id: [u8; 8],
}

impl Header {
    pub fn version_str(&self) -> &str {
        let n = self.version.iter().position(|b| *b == 0).unwrap_or(32);
        core::str::from_utf8(&self.version[..n]).unwrap_or("?")
    }
}

pub fn key_id(public: &[u8; 32]) -> [u8; 8] {
    crypto::sha2::Sha256::digest(public)[..8].try_into().unwrap()
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Checks the header's signature against `public` and decodes it.
pub fn verify_header(h: &[u8], public: &[u8; 32]) -> Result<Header, Error> {
    if h.len() < HEADER || h[0..8] != MAGIC {
        return Err(Error::NotAnImage);
    }
    let sig: [u8; 64] = h[SIGNED..SIGNED + 64].try_into().unwrap();
    if !crypto::ed25519::verify(public, &h[..SIGNED], &sig) {
        return Err(Error::BadSignature);
    }
    let hdr = Header {
        kernel: (u64_at(h, 16), u64_at(h, 24)),
        bundle: (u64_at(h, 32), u64_at(h, 40)),
        version: h[48..80].try_into().unwrap(),
        payload_hash: h[80..112].try_into().unwrap(),
        payload_len: u64_at(h, 112),
        key_id: h[120..128].try_into().unwrap(),
    };
    let fits = |(off, len): (u64, u64)| off.checked_add(len).is_some_and(|end| end <= hdr.payload_len);
    if !fits(hdr.kernel) || !fits(hdr.bundle) {
        return Err(Error::OutOfRange);
    }
    Ok(hdr)
}

/// Checks the payload (the bytes after the header) against the signed hash.
pub fn verify_payload(h: &Header, payload: &[u8]) -> Result<(), Error> {
    if payload.len() as u64 != h.payload_len {
        return Err(Error::OutOfRange);
    }
    if crypto::sha2::Sha256::digest(payload) != h.payload_hash {
        return Err(Error::BadHash);
    }
    Ok(())
}

/// Builds a signed image (the dev tool's side).
pub fn build(kernel: &[u8], bundle: &[u8], version: &str, seed: &[u8; 32]) -> alloc::vec::Vec<u8> {
    let public = crypto::ed25519::public_key(seed);
    let mut payload = alloc::vec::Vec::with_capacity(kernel.len() + bundle.len());
    payload.extend_from_slice(kernel);
    payload.extend_from_slice(bundle);
    let mut h = [0u8; HEADER];
    h[0..8].copy_from_slice(&MAGIC);
    h[8..12].copy_from_slice(&(HEADER as u32).to_le_bytes());
    h[12..16].copy_from_slice(&1u32.to_le_bytes());
    h[16..24].copy_from_slice(&0u64.to_le_bytes());
    h[24..32].copy_from_slice(&(kernel.len() as u64).to_le_bytes());
    h[32..40].copy_from_slice(&(kernel.len() as u64).to_le_bytes());
    h[40..48].copy_from_slice(&(bundle.len() as u64).to_le_bytes());
    let v = version.as_bytes();
    h[48..48 + v.len().min(31)].copy_from_slice(&v[..v.len().min(31)]);
    h[80..112].copy_from_slice(&crypto::sha2::Sha256::digest(&payload));
    h[112..120].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    h[120..128].copy_from_slice(&key_id(&public));
    let sig = crypto::ed25519::sign(seed, &h[..SIGNED]);
    h[SIGNED..SIGNED + 64].copy_from_slice(&sig);
    let mut out = alloc::vec::Vec::from(&h[..]);
    out.extend_from_slice(&payload);
    out
}
