//! X25519 (RFC 7748): Montgomery-ladder scalar multiplication on Curve25519
//! with field elements in radix 2^51. Constant time: no secret-dependent
//! branches or memory accesses.

pub(crate) type Fe = [u64; 5];

const MASK51: u64 = (1 << 51) - 1;

pub(crate) fn fe_from_bytes(b: &[u8; 32]) -> Fe {
    let load = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    [
        load(0) & MASK51,
        (load(6) >> 3) & MASK51,
        (load(12) >> 6) & MASK51,
        (load(19) >> 1) & MASK51,
        (load(24) >> 12) & MASK51, // drops the top bit (RFC 7748 §5)
    ]
}

pub(crate) fn fe_carry(mut h: Fe) -> Fe {
    for _ in 0..2 {
        let c0 = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c0;
        let c1 = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c1;
        let c2 = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c2;
        let c3 = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c3;
        let c4 = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c4 * 19;
    }
    h
}

pub(crate) fn fe_to_bytes(h: &Fe) -> [u8; 32] {
    let mut h = fe_carry(*h);
    // Fully reduce: compute h - p and keep it if non-negative.
    let mut q = (h[0] + 19) >> 51;
    q = (h[1] + q) >> 51;
    q = (h[2] + q) >> 51;
    q = (h[3] + q) >> 51;
    q = (h[4] + q) >> 51;
    h[0] += 19 * q;
    let c = h[0] >> 51;
    h[0] &= MASK51;
    h[1] += c;
    let c = h[1] >> 51;
    h[1] &= MASK51;
    h[2] += c;
    let c = h[2] >> 51;
    h[2] &= MASK51;
    h[3] += c;
    let c = h[3] >> 51;
    h[3] &= MASK51;
    h[4] += c;
    h[4] &= MASK51;
    let mut out = [0u8; 32];
    let words = [
        h[0] | h[1] << 51,
        h[1] >> 13 | h[2] << 38,
        h[2] >> 26 | h[3] << 25,
        h[3] >> 39 | h[4] << 12,
    ];
    for (i, w) in words.iter().enumerate() {
        out[8 * i..8 * i + 8].copy_from_slice(&w.to_le_bytes());
    }
    out
}

pub(crate) fn fe_add(a: &Fe, b: &Fe) -> Fe {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3], a[4] + b[4]]
}

/// a - b, with 4p added so limbs never go negative.
pub(crate) fn fe_sub(a: &Fe, b: &Fe) -> Fe {
    fe_carry([
        (a[0] + 0x1F_FFFF_FFFF_FFB4) - b[0],
        (a[1] + 0x1F_FFFF_FFFF_FFFC) - b[1],
        (a[2] + 0x1F_FFFF_FFFF_FFFC) - b[2],
        (a[3] + 0x1F_FFFF_FFFF_FFFC) - b[3],
        (a[4] + 0x1F_FFFF_FFFF_FFFC) - b[4],
    ])
}

pub(crate) fn fe_mul(a: &Fe, b: &Fe) -> Fe {
    let m = |x: u64, y: u64| (x as u128) * (y as u128);
    let b1 = b[1] * 19;
    let b2 = b[2] * 19;
    let b3 = b[3] * 19;
    let b4 = b[4] * 19;
    let t0 = m(a[0], b[0]) + m(a[1], b4) + m(a[2], b3) + m(a[3], b2) + m(a[4], b1);
    let t1 = m(a[0], b[1]) + m(a[1], b[0]) + m(a[2], b4) + m(a[3], b3) + m(a[4], b2);
    let t2 = m(a[0], b[2]) + m(a[1], b[1]) + m(a[2], b[0]) + m(a[3], b4) + m(a[4], b3);
    let t3 = m(a[0], b[3]) + m(a[1], b[2]) + m(a[2], b[1]) + m(a[3], b[0]) + m(a[4], b4);
    let t4 = m(a[0], b[4]) + m(a[1], b[3]) + m(a[2], b[2]) + m(a[3], b[1]) + m(a[4], b[0]);
    reduce_wide([t0, t1, t2, t3, t4])
}

fn reduce_wide(t: [u128; 5]) -> Fe {
    let mut r = [0u64; 5];
    let mut carry: u128 = 0;
    for i in 0..5 {
        let v = t[i] + carry;
        r[i] = (v as u64) & MASK51;
        carry = v >> 51;
    }
    r[0] += (carry as u64) * 19;
    fe_carry(r)
}

pub(crate) fn fe_sq(a: &Fe) -> Fe {
    fe_mul(a, a)
}

fn fe_mul_small(a: &Fe, k: u64) -> Fe {
    let t = [
        a[0] as u128 * k as u128,
        a[1] as u128 * k as u128,
        a[2] as u128 * k as u128,
        a[3] as u128 * k as u128,
        a[4] as u128 * k as u128,
    ];
    reduce_wide(t)
}

/// a^(p-2) = a^-1 (Fermat), via the standard addition chain.
pub(crate) fn fe_invert(z: &Fe) -> Fe {
    let sq_n = |x: &Fe, n: u32| {
        let mut y = *x;
        for _ in 0..n {
            y = fe_sq(&y);
        }
        y
    };
    let z2 = fe_sq(z);
    let z9 = fe_mul(&sq_n(&z2, 2), z);
    let z11 = fe_mul(&z9, &z2);
    let z2_5_0 = fe_mul(&fe_sq(&z11), &z9);
    let z2_10_0 = fe_mul(&sq_n(&z2_5_0, 5), &z2_5_0);
    let z2_20_0 = fe_mul(&sq_n(&z2_10_0, 10), &z2_10_0);
    let z2_40_0 = fe_mul(&sq_n(&z2_20_0, 20), &z2_20_0);
    let z2_50_0 = fe_mul(&sq_n(&z2_40_0, 10), &z2_10_0);
    let z2_100_0 = fe_mul(&sq_n(&z2_50_0, 50), &z2_50_0);
    let z2_200_0 = fe_mul(&sq_n(&z2_100_0, 100), &z2_100_0);
    let z2_250_0 = fe_mul(&sq_n(&z2_200_0, 50), &z2_50_0);
    fe_mul(&sq_n(&z2_250_0, 5), &z11)
}

fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = 0u64.wrapping_sub(swap);
    for i in 0..5 {
        let t = mask & (a[i] ^ b[i]);
        a[i] ^= t;
        b[i] ^= t;
    }
}

/// X25519(scalar, u): the shared secret or public key.
pub fn x25519(scalar: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let x1 = fe_from_bytes(u);
    let mut x2: Fe = [1, 0, 0, 0, 0];
    let mut z2: Fe = [0; 5];
    let mut x3 = x1;
    let mut z3: Fe = [1, 0, 0, 0, 0];
    let mut swap = 0u64;
    for t in (0..255).rev() {
        let bit = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= bit;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = bit;
        let a = fe_add(&x2, &z2);
        let aa = fe_sq(&a);
        let b = fe_sub(&x2, &z2);
        let bb = fe_sq(&b);
        let e = fe_sub(&aa, &bb);
        let c = fe_add(&x3, &z3);
        let d = fe_sub(&x3, &z3);
        let da = fe_mul(&d, &a);
        let cb = fe_mul(&c, &b);
        x3 = fe_sq(&fe_add(&da, &cb));
        z3 = fe_mul(&x1, &fe_sq(&fe_sub(&da, &cb)));
        x2 = fe_mul(&aa, &bb);
        z2 = fe_mul(&e, &fe_add(&aa, &fe_mul_small(&e, 121_665)));
    }
    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);
    fe_to_bytes(&fe_mul(&x2, &fe_invert(&z2)))
}

pub const BASE_POINT: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 9;
    b
};

pub fn public_key(private: &[u8; 32]) -> [u8; 32] {
    x25519(private, &BASE_POINT)
}
