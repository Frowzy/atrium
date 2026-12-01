//! HMAC-DRBG with SHA-256 (NIST SP 800-90A), seeded and periodically
//! reseeded from the kernel's hardware entropy.

use crate::{HashAlg, hmac};

pub struct Drbg {
    k: [u8; 32],
    v: [u8; 32],
    generated: u64,
}

impl Drbg {
    pub fn new(seed: &[u8]) -> Drbg {
        let mut d = Drbg { k: [0; 32], v: [1; 32], generated: 0 };
        d.update(seed);
        d
    }

    fn update(&mut self, data: &[u8]) {
        let k = hmac(HashAlg::Sha256, &self.k, &[&self.v, &[0], data]);
        self.k.copy_from_slice(&k);
        let v = hmac(HashAlg::Sha256, &self.k, &[&self.v]);
        self.v.copy_from_slice(&v);
        if !data.is_empty() {
            let k = hmac(HashAlg::Sha256, &self.k, &[&self.v, &[1], data]);
            self.k.copy_from_slice(&k);
            let v = hmac(HashAlg::Sha256, &self.k, &[&self.v]);
            self.v.copy_from_slice(&v);
        }
    }

    pub fn reseed(&mut self, entropy: &[u8]) {
        self.update(entropy);
        self.generated = 0;
    }

    pub fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(32) {
            let v = hmac(HashAlg::Sha256, &self.k, &[&self.v]);
            self.v.copy_from_slice(&v);
            chunk.copy_from_slice(&self.v[..chunk.len()]);
        }
        self.update(&[]);
        self.generated += out.len() as u64;
    }

    pub fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0u8; N];
        self.fill(&mut b);
        b
    }

    /// Bytes produced since the last reseed (callers reseed periodically).
    pub fn generated(&self) -> u64 {
        self.generated
    }
}
