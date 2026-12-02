//! Atrium's cryptography, written from the primary specifications:
//! FIPS 180-4 (SHA-2), RFC 2104/5869 (HMAC/HKDF), RFC 7748 (X25519),
//! RFC 8439 (ChaCha20-Poly1305), FIPS 197 + SP 800-38D (AES-GCM),
//! RFC 8017 (RSA signatures), SP 800-90A (HMAC-DRBG).
//!
//! Secret-dependent code avoids secret-dependent branches and table lookups:
//! X25519 uses a constant-time ladder, AES uses AES-NI or an arithmetic
//! (table-free) S-box, GHASH and Poly1305 use masked arithmetic.
#![no_std]

extern crate alloc;

pub mod aes;
pub mod chacha;
pub mod drbg;
pub mod ed25519;
pub mod rsa;
pub mod sha2;
pub mod x25519;

use alloc::vec::Vec;
use sha2::{Sha256, Sha512};

/// The hash functions TLS 1.3 needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    pub fn len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
            HashAlg::Sha512 => 64,
        }
    }
    pub fn block_len(self) -> usize {
        match self {
            HashAlg::Sha256 => 64,
            _ => 128,
        }
    }
    pub fn hasher(self) -> Hasher {
        match self {
            HashAlg::Sha256 => Hasher::Sha256(Sha256::new()),
            HashAlg::Sha384 => Hasher::Sha512(Sha512::new384()),
            HashAlg::Sha512 => Hasher::Sha512(Sha512::new()),
        }
    }
    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        let mut h = self.hasher();
        h.update(data);
        h.finish()
    }
}

#[derive(Clone)]
pub enum Hasher {
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha512(h) => h.update(data),
        }
    }
    pub fn finish(self) -> Vec<u8> {
        match self {
            Hasher::Sha256(h) => h.finish().to_vec(),
            Hasher::Sha512(h) => {
                let (out, n) = h.finish();
                out[..n].to_vec()
            }
        }
    }
}

/// HMAC (RFC 2104).
pub fn hmac(alg: HashAlg, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let block = alg.block_len();
    let mut k = if key.len() > block { alg.digest(key) } else { key.to_vec() };
    k.resize(block, 0);
    let mut inner = alg.hasher();
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    inner.update(&ipad);
    for p in parts {
        inner.update(p);
    }
    let inner = inner.finish();
    let mut outer = alg.hasher();
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    outer.update(&opad);
    outer.update(&inner);
    outer.finish()
}

/// HKDF-Extract (RFC 5869).
/// PBKDF2-HMAC-SHA256 (RFC 8018) for one 32-byte block: turns a passphrase
/// into a key, slowly on purpose.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    use sha2::Sha256;
    // HMAC with the key's inner and outer states computed once.
    let mut k = [0u8; 64];
    if password.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(password));
    } else {
        k[..password.len()].copy_from_slice(password);
    }
    let (mut inner, mut outer) = (Sha256::new(), Sha256::new());
    inner.update(&k.map(|b| b ^ 0x36));
    outer.update(&k.map(|b| b ^ 0x5c));
    let prf = |parts: &[&[u8]]| {
        let mut i = inner.clone();
        for p in parts {
            i.update(p);
        }
        let mut o = outer.clone();
        o.update(&i.finish());
        o.finish()
    };
    let mut u = prf(&[salt, &1u32.to_be_bytes()]);
    let mut out = u;
    for _ in 1..iterations {
        u = prf(&[&u]);
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

pub fn hkdf_extract(alg: HashAlg, salt: &[u8], ikm: &[u8]) -> Vec<u8> {
    let zeros = alloc::vec![0u8; alg.len()];
    hmac(alg, if salt.is_empty() { &zeros } else { salt }, &[ikm])
}

/// HKDF-Expand (RFC 5869).
pub fn hkdf_expand(alg: HashAlg, prk: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut t: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while out.len() < len {
        t = hmac(alg, prk, &[&t, info, &[counter]]);
        let take = (len - out.len()).min(t.len());
        out.extend_from_slice(&t[..take]);
        counter += 1;
    }
    out
}

/// Constant-time equality of two byte strings of equal length.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn hex(bytes: &[u8]) -> alloc::string::String {
    let mut s = alloc::string::String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xF) as u32, 16).unwrap());
    }
    s
}

pub fn unhex(s: &str) -> Vec<u8> {
    let digits: Vec<u8> =
        s.bytes().filter(|c| c.is_ascii_hexdigit()).map(|c| (c as char).to_digit(16).unwrap() as u8).collect();
    digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
}

#[cfg(test)]
mod tests;
