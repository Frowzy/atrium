//! RSA signature verification (RFC 8017): RSASSA-PKCS1-v1_5 and RSASSA-PSS,
//! on top of a small Montgomery big-integer core. Verification only works
//! with public values, so it does not need to be constant time.

use crate::HashAlg;
use alloc::vec;
use alloc::vec::Vec;

type Limbs = Vec<u64>;

fn from_be(bytes: &[u8]) -> Limbs {
    let mut v = Vec::with_capacity(bytes.len().div_ceil(8));
    for chunk in bytes.rchunks(8) {
        let mut b = [0u8; 8];
        b[8 - chunk.len()..].copy_from_slice(chunk);
        v.push(u64::from_be_bytes(b));
    }
    while v.len() > 1 && *v.last().unwrap() == 0 {
        v.pop();
    }
    v
}

fn to_be(limbs: &[u64], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for (i, limb) in limbs.iter().enumerate() {
        for (j, b) in limb.to_le_bytes().iter().enumerate() {
            let pos = i * 8 + j;
            if pos < len {
                out[len - 1 - pos] = *b;
            }
        }
    }
    out
}

/// a >= b for equal-length limb vectors (little endian).
fn ge(a: &[u64], b: &[u64]) -> bool {
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn sub_in_place(a: &mut [u64], b: &[u64]) {
    let mut borrow = 0u64;
    for i in 0..a.len() {
        let (d1, o1) = a[i].overflowing_sub(b[i]);
        let (d2, o2) = d1.overflowing_sub(borrow);
        a[i] = d2;
        borrow = (o1 | o2) as u64;
    }
}

struct Montgomery {
    n: Limbs,
    n0inv: u64,
    r2: Limbs,
}

impl Montgomery {
    fn new(n: Limbs) -> Montgomery {
        let l = n.len();
        // n0inv = -n^-1 mod 2^64 (Newton iteration).
        let mut inv = 1u64;
        for _ in 0..7 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(inv)));
        }
        // R^2 mod n by doubling 1 a total of 2 * 64 * l times.
        let mut r = vec![0u64; l + 1];
        r[0] = 1;
        let mut n_ext = n.clone();
        n_ext.push(0);
        for _ in 0..(128 * l) {
            let mut carry = 0;
            for limb in r.iter_mut() {
                let next = *limb >> 63;
                *limb = (*limb << 1) | carry;
                carry = next;
            }
            if ge(&r, &n_ext) {
                sub_in_place(&mut r, &n_ext);
            }
        }
        r.truncate(l);
        Montgomery { n, n0inv: inv.wrapping_neg(), r2: r }
    }

    /// a * b * R^-1 mod n (CIOS).
    fn mul(&self, a: &[u64], b: &[u64]) -> Limbs {
        let l = self.n.len();
        let mut t = vec![0u64; l + 2];
        for i in 0..l {
            let mut carry: u128 = 0;
            for j in 0..l {
                let v = t[j] as u128 + a[j] as u128 * b[i] as u128 + carry;
                t[j] = v as u64;
                carry = v >> 64;
            }
            let v = t[l] as u128 + carry;
            t[l] = v as u64;
            t[l + 1] = (v >> 64) as u64;
            let m = t[0].wrapping_mul(self.n0inv);
            let v = t[0] as u128 + m as u128 * self.n[0] as u128;
            let mut carry = v >> 64;
            for j in 1..l {
                let v = t[j] as u128 + m as u128 * self.n[j] as u128 + carry;
                t[j - 1] = v as u64;
                carry = v >> 64;
            }
            let v = t[l] as u128 + carry;
            t[l - 1] = v as u64;
            t[l] = t[l + 1] + (v >> 64) as u64;
        }
        let mut res = t[..l + 1].to_vec();
        let mut n_ext = self.n.clone();
        n_ext.push(0);
        if ge(&res, &n_ext) {
            sub_in_place(&mut res, &n_ext);
        }
        res.truncate(l);
        res
    }

    fn pow(&self, base: &[u64], exp: &[u64]) -> Limbs {
        let l = self.n.len();
        let mut b = base.to_vec();
        b.resize(l, 0);
        let bm = self.mul(&b, &self.r2);
        let mut one = vec![0u64; l];
        one[0] = 1;
        let mut acc = self.mul(&one, &self.r2);
        let bits = exp.len() * 64;
        let mut started = false;
        for i in (0..bits).rev() {
            if started {
                acc = self.mul(&acc, &acc);
            }
            if exp[i / 64] >> (i % 64) & 1 == 1 {
                acc = self.mul(&acc, &bm);
                started = true;
            }
        }
        self.mul(&acc, &one)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsaPublicKey {
    n: Vec<u8>,
    e: Vec<u8>,
}

fn strip(b: &[u8]) -> &[u8] {
    let i = b.iter().position(|&x| x != 0).unwrap_or(b.len());
    &b[i..]
}

impl RsaPublicKey {
    /// From big-endian modulus and exponent (as found in X.509).
    pub fn new(n: &[u8], e: &[u8]) -> Option<RsaPublicKey> {
        let (n, e) = (strip(n), strip(e));
        let bits = n.len() * 8 - n.first()?.leading_zeros() as usize;
        if !(1024..=8192).contains(&bits) || n.last()? & 1 == 0 || e.is_empty() || e.len() > 8 || e.last()? & 1 == 0 {
            return None;
        }
        Some(RsaPublicKey { n: n.to_vec(), e: e.to_vec() })
    }

    pub fn bits(&self) -> usize {
        self.n.len() * 8 - self.n[0].leading_zeros() as usize
    }

    /// s^e mod n as a k-byte string, or None if s >= n.
    fn public_op(&self, sig: &[u8]) -> Option<Vec<u8>> {
        let k = self.n.len();
        if sig.len() != k {
            return None;
        }
        let n = from_be(&self.n);
        let s = from_be(sig);
        let mut s_ext = s.clone();
        s_ext.resize(n.len(), 0);
        if s.len() > n.len() || ge(&s_ext, &n) {
            return None;
        }
        let m = Montgomery::new(n);
        Some(to_be(&m.pow(&s_ext, &from_be(&self.e)), k))
    }

    pub fn verify_pkcs1v15(&self, alg: HashAlg, msg: &[u8], sig: &[u8]) -> bool {
        let Some(em) = self.public_op(sig) else { return false };
        let prefix: &[u8] = match alg {
            HashAlg::Sha256 => &[0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20],
            HashAlg::Sha384 => &[0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05, 0x00, 0x04, 0x30],
            HashAlg::Sha512 => &[0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03, 0x05, 0x00, 0x04, 0x40],
        };
        let digest = alg.digest(msg);
        let t_len = prefix.len() + digest.len();
        let k = em.len();
        if k < t_len + 11 {
            return false;
        }
        let mut expected = vec![0xFFu8; k];
        expected[0] = 0;
        expected[1] = 1;
        expected[k - t_len - 1] = 0;
        expected[k - t_len..k - digest.len()].copy_from_slice(prefix);
        expected[k - digest.len()..].copy_from_slice(&digest);
        crate::ct_eq(&em, &expected)
    }

    /// RSASSA-PSS with MGF1 using the same hash and a salt as long as the
    /// hash (the parameters TLS 1.3 mandates).
    pub fn verify_pss(&self, alg: HashAlg, msg: &[u8], sig: &[u8]) -> bool {
        let Some(m) = self.public_op(sig) else { return false };
        let h_len = alg.len();
        let s_len = h_len;
        let em_bits = self.bits() - 1;
        let em_len = em_bits.div_ceil(8);
        let em = &m[m.len() - em_len..];
        if m.len() > em_len && m[0] != 0 {
            return false;
        }
        if em_len < h_len + s_len + 2 || *em.last().unwrap() != 0xbc {
            return false;
        }
        let db_len = em_len - h_len - 1;
        let (masked_db, h) = (&em[..db_len], &em[db_len..db_len + h_len]);
        let unused_bits = 8 * em_len - em_bits;
        if unused_bits > 0 && masked_db[0] >> (8 - unused_bits) != 0 {
            return false;
        }
        let mask = mgf1(alg, h, db_len);
        let mut db: Vec<u8> = masked_db.iter().zip(mask.iter()).map(|(a, b)| a ^ b).collect();
        if unused_bits > 0 {
            db[0] &= 0xFF >> unused_bits;
        }
        let ps_len = db_len - s_len - 1;
        if db[..ps_len].iter().any(|&b| b != 0) || db[ps_len] != 1 {
            return false;
        }
        let salt = &db[ps_len + 1..];
        let mut h2 = alg.hasher();
        h2.update(&[0u8; 8]);
        h2.update(&alg.digest(msg));
        h2.update(salt);
        crate::ct_eq(&h2.finish(), h)
    }
}

fn mgf1(alg: HashAlg, seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + alg.len());
    let mut counter = 0u32;
    while out.len() < len {
        let mut h = alg.hasher();
        h.update(seed);
        h.update(&counter.to_be_bytes());
        out.extend_from_slice(&h.finish());
        counter += 1;
    }
    out.truncate(len);
    out
}
