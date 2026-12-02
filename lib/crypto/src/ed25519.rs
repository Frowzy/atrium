//! Ed25519 signatures (RFC 8032 §5.1), on the field arithmetic of X25519.
//! Verification is what Ignition needs to check system images; signing is
//! for the dev tool that makes them. Neither is constant-time: verifying
//! handles no secrets, and the signing key is a dev key on the host.

use crate::sha2::Sha512;
use crate::x25519::{Fe, fe_add, fe_from_bytes, fe_invert, fe_mul, fe_sq, fe_sub, fe_to_bytes};

/// A point in extended coordinates (X:Y:Z:T), x = X/Z, y = Y/Z, xy = T/Z.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

const ZERO: Fe = [0; 5];
const ONE: Fe = [1, 0, 0, 0, 0];

fn small(v: u64) -> Fe {
    [v, 0, 0, 0, 0]
}

/// d = -121665/121666.
fn d() -> Fe {
    fe_mul(&fe_sub(&ZERO, &small(121665)), &fe_invert(&small(121666)))
}

/// √-1 mod p.
const SQRT_M1: [u8; 32] = [
    0xb0, 0xa0, 0x0e, 0x4a, 0x27, 0x1b, 0xee, 0xc4, 0x78, 0xe4, 0x2f, 0xad, 0x06, 0x18, 0x43, 0x2f, 0xa7, 0xd7, 0xfb, 0x3d, 0x99, 0x00, 0x4d, 0x2b, 0x0b, 0xdf, 0xc1, 0x4f,
    0x80, 0x24, 0x83, 0x2b,
];

/// The group order L = 2^252 + 27742317777372353535851937790883648493.
const L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// The base point's encoding: y = 4/5, x even.
const BASE: [u8; 32] = [
    0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
    0x66, 0x66, 0x66, 0x66,
];

fn fe_eq(a: &Fe, b: &Fe) -> bool {
    fe_to_bytes(a) == fe_to_bytes(b)
}

fn fe_neg(a: &Fe) -> Fe {
    fe_sub(&ZERO, a)
}

fn is_negative(a: &Fe) -> bool {
    fe_to_bytes(a)[0] & 1 == 1
}

fn fe_sqn(a: &Fe, n: usize) -> Fe {
    let mut r = *a;
    for _ in 0..n {
        r = fe_sq(&r);
    }
    r
}

/// z^((p-5)/8) = z^(2^252 - 3).
fn pow22523(z: &Fe) -> Fe {
    let t0 = fe_sq(z);
    let t1 = fe_mul(z, &fe_sqn(&t0, 2));
    let t0 = fe_mul(&t0, &t1); // z^11
    let t0 = fe_mul(&t1, &fe_sq(&t0)); // 2^5 - 1
    let t0 = fe_mul(&fe_sqn(&t0, 5), &t0); // 2^10 - 1
    let t1 = fe_mul(&fe_sqn(&t0, 10), &t0); // 2^20 - 1
    let t1 = fe_mul(&fe_sqn(&t1, 20), &t1); // 2^40 - 1
    let t0 = fe_mul(&fe_sqn(&t1, 10), &t0); // 2^50 - 1
    let t1 = fe_mul(&fe_sqn(&t0, 50), &t0); // 2^100 - 1
    let t1 = fe_mul(&fe_sqn(&t1, 100), &t1); // 2^200 - 1
    let t0 = fe_mul(&fe_sqn(&t1, 50), &t0); // 2^250 - 1
    fe_mul(&fe_sqn(&t0, 2), z) // 2^252 - 3
}

impl Point {
    fn identity() -> Point {
        Point { x: ZERO, y: ONE, z: ONE, t: ZERO }
    }

    fn add(&self, q: &Point) -> Point {
        let d2 = fe_add(&d(), &d());
        let a = fe_mul(&fe_sub(&self.y, &self.x), &fe_sub(&q.y, &q.x));
        let b = fe_mul(&fe_add(&self.y, &self.x), &fe_add(&q.y, &q.x));
        let c = fe_mul(&fe_mul(&self.t, &d2), &q.t);
        let dd = fe_mul(&fe_add(&self.z, &self.z), &q.z);
        let e = fe_sub(&b, &a);
        let f = fe_sub(&dd, &c);
        let g = fe_add(&dd, &c);
        let h = fe_add(&b, &a);
        Point { x: fe_mul(&e, &f), y: fe_mul(&g, &h), t: fe_mul(&e, &h), z: fe_mul(&f, &g) }
    }

    /// [s]P for a little-endian scalar.
    fn mul(&self, s: &[u8; 32]) -> Point {
        let mut r = Point::identity();
        for i in (0..256).rev() {
            r = r.add(&r);
            if s[i / 8] >> (i % 8) & 1 == 1 {
                r = r.add(self);
            }
        }
        r
    }

    fn encode(&self) -> [u8; 32] {
        let zi = fe_invert(&self.z);
        let x = fe_mul(&self.x, &zi);
        let y = fe_mul(&self.y, &zi);
        let mut out = fe_to_bytes(&y);
        out[31] |= (is_negative(&x) as u8) << 7;
        out
    }

    fn decode(b: &[u8; 32]) -> Option<Point> {
        let sign = b[31] >> 7;
        let mut yb = *b;
        yb[31] &= 0x7F;
        let y = fe_from_bytes(&yb);
        if fe_to_bytes(&y) != yb {
            return None; // not canonical (y ≥ p)
        }
        let yy = fe_sq(&y);
        let u = fe_sub(&yy, &ONE);
        let v = fe_add(&fe_mul(&d(), &yy), &ONE);
        // x = u v^3 (u v^7)^((p-5)/8)
        let v3 = fe_mul(&fe_sq(&v), &v);
        let v7 = fe_mul(&fe_sq(&v3), &v);
        let mut x = fe_mul(&fe_mul(&u, &v3), &pow22523(&fe_mul(&u, &v7)));
        let vxx = fe_mul(&v, &fe_sq(&x));
        if !fe_eq(&vxx, &u) {
            if fe_eq(&vxx, &fe_neg(&u)) {
                x = fe_mul(&x, &fe_from_bytes(&SQRT_M1));
            } else {
                return None;
            }
        }
        if fe_eq(&x, &ZERO) && sign == 1 {
            return None;
        }
        if is_negative(&x) != (sign == 1) {
            x = fe_neg(&x);
        }
        Some(Point { x, y, z: ONE, t: fe_mul(&x, &y) })
    }
}

fn base() -> Point {
    Point::decode(&BASE).expect("the base point decodes")
}

/// Compares little-endian 256-bit numbers.
fn lt(a: &[u8; 32], b: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

fn sub_l(a: &mut [u8; 33]) {
    let mut borrow = 0i16;
    for i in 0..33 {
        let l = if i < 32 { L[i] as i16 } else { 0 };
        let v = a[i] as i16 - l - borrow;
        borrow = (v < 0) as i16;
        a[i] = v.rem_euclid(256) as u8;
    }
}

/// A little-endian number of any length, reduced mod L (bit by bit:
/// slow, simple, and plenty fast for one signature).
fn reduce(n: &[u8]) -> [u8; 32] {
    let mut r = [0u8; 33];
    for i in (0..n.len() * 8).rev() {
        // r = 2r + bit
        let mut carry = n[i / 8] >> (i % 8) & 1;
        for b in r.iter_mut() {
            let v = (*b as u16) << 1 | carry as u16;
            *b = v as u8;
            carry = (v >> 8) as u8;
        }
        let ge = r[32] != 0 || !lt(r[..32].try_into().unwrap(), &L);
        if ge {
            sub_l(&mut r);
        }
    }
    r[..32].try_into().unwrap()
}

/// (a·b + c) mod L.
fn mul_add(a: &[u8; 32], b: &[u8; 32], c: &[u8; 32]) -> [u8; 32] {
    let mut prod = [0u32; 65];
    for i in 0..32 {
        for j in 0..32 {
            prod[i + j] += a[i] as u32 * b[j] as u32;
        }
    }
    for (i, x) in c.iter().enumerate() {
        prod[i] += *x as u32;
    }
    let mut bytes = [0u8; 65];
    let mut carry = 0u32;
    for i in 0..65 {
        let v = prod[i] + carry;
        bytes[i] = v as u8;
        carry = v >> 8;
    }
    reduce(&bytes)
}

fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finish().0
}

fn expand(seed: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let h = sha512(&[seed]);
    let mut a: [u8; 32] = h[..32].try_into().unwrap();
    a[0] &= 248;
    a[31] &= 127;
    a[31] |= 64;
    (a, h[32..].try_into().unwrap())
}

/// The public key for a 32-byte secret seed.
pub fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    base().mul(&expand(seed).0).encode()
}

pub fn sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let (a, prefix) = expand(seed);
    let public = base().mul(&a).encode();
    let r = reduce(&sha512(&[&prefix, message]));
    let big_r = base().mul(&r).encode();
    let k = reduce(&sha512(&[&big_r, &public, message]));
    let s = mul_add(&k, &a, &r);
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&big_r);
    sig[32..].copy_from_slice(&s);
    sig
}

/// Checks [S]B = R + [k]A, with S < L and A a valid point.
pub fn verify(public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Some(a) = Point::decode(public) else { return false };
    let r: [u8; 32] = signature[..32].try_into().unwrap();
    let s: [u8; 32] = signature[32..].try_into().unwrap();
    if !lt(&s, &L) {
        return false;
    }
    let k = reduce(&sha512(&[&r, public, message]));
    // -k mod L, so that [S]B + [-k]A should equal R.
    let mut neg_k = [0u8; 33];
    neg_k[..32].copy_from_slice(&L);
    let mut borrow = 0i16;
    for i in 0..32 {
        let v = neg_k[i] as i16 - k[i] as i16 - borrow;
        borrow = (v < 0) as i16;
        neg_k[i] = v.rem_euclid(256) as u8;
    }
    let neg_k: [u8; 32] = neg_k[..32].try_into().unwrap();
    let check = base().mul(&s).add(&a.mul(&neg_k));
    check.encode() == r
}
