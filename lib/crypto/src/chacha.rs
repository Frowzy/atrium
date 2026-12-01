//! ChaCha20, Poly1305 and the ChaCha20-Poly1305 AEAD (RFC 8439).

use alloc::vec::Vec;

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut s = [0u32; 16];
    s[0..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    for i in 0..8 {
        s[4 + i] = u32::from_le_bytes(key[4 * i..4 * i + 4].try_into().unwrap());
    }
    s[12] = counter;
    for i in 0..3 {
        s[13 + i] = u32::from_le_bytes(nonce[4 * i..4 * i + 4].try_into().unwrap());
    }
    let init = s;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[4 * i..4 * i + 4].copy_from_slice(&s[i].wrapping_add(init[i]).to_le_bytes());
    }
    out
}

pub fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        let ks = chacha20_block(key, counter.wrapping_add(i as u32), nonce);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
    }
}

/// Poly1305 one-time authenticator (radix 2^26 arithmetic).
pub struct Poly1305 {
    r: [u32; 5],
    h: [u32; 5],
    pad: [u32; 4],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    pub fn new(key: &[u8; 32]) -> Self {
        let le = |i: usize| u32::from_le_bytes(key[i..i + 4].try_into().unwrap());
        let r = [
            le(0) & 0x3ff_ffff,
            (le(3) >> 2) & 0x3ff_ff03,
            (le(6) >> 4) & 0x3ff_c0ff,
            (le(9) >> 6) & 0x3f0_3fff,
            (le(12) >> 8) & 0x00f_ffff,
        ];
        Poly1305 { r, h: [0; 5], pad: [le(16), le(20), le(24), le(28)], buf: [0; 16], buf_len: 0 }
    }

    fn block(&mut self, m: &[u8; 16], hibit: u32) {
        let le = |i: usize| u32::from_le_bytes(m[i..i + 4].try_into().unwrap());
        let [r0, r1, r2, r3, r4] = self.r.map(|x| x as u64);
        let (s1, s2, s3, s4) = (r1 * 5, r2 * 5, r3 * 5, r4 * 5);
        let mut h = self.h.map(|x| x as u64);
        h[0] += (le(0) & 0x3ff_ffff) as u64;
        h[1] += ((le(3) >> 2) & 0x3ff_ffff) as u64;
        h[2] += ((le(6) >> 4) & 0x3ff_ffff) as u64;
        h[3] += ((le(9) >> 6) & 0x3ff_ffff) as u64;
        h[4] += ((le(12) >> 8) | (hibit << 24)) as u64;
        let d0 = h[0] * r0 + h[1] * s4 + h[2] * s3 + h[3] * s2 + h[4] * s1;
        let mut d1 = h[0] * r1 + h[1] * r0 + h[2] * s4 + h[3] * s3 + h[4] * s2;
        let mut d2 = h[0] * r2 + h[1] * r1 + h[2] * r0 + h[3] * s4 + h[4] * s3;
        let mut d3 = h[0] * r3 + h[1] * r2 + h[2] * r1 + h[3] * r0 + h[4] * s4;
        let mut d4 = h[0] * r4 + h[1] * r3 + h[2] * r2 + h[3] * r1 + h[4] * r0;
        let mut c = d0 >> 26;
        let mut h0 = d0 & 0x3ff_ffff;
        d1 += c;
        c = d1 >> 26;
        let h1 = d1 & 0x3ff_ffff;
        d2 += c;
        c = d2 >> 26;
        let h2 = d2 & 0x3ff_ffff;
        d3 += c;
        c = d3 >> 26;
        let h3 = d3 & 0x3ff_ffff;
        d4 += c;
        c = d4 >> 26;
        let h4 = d4 & 0x3ff_ffff;
        h0 += c * 5;
        let c = h0 >> 26;
        h0 &= 0x3ff_ffff;
        self.h = [h0 as u32, (h1 + c) as u32, h2 as u32, h3 as u32, h4 as u32];
    }

    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let n = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + n].copy_from_slice(&data[..n]);
            self.buf_len += n;
            data = &data[n..];
            if self.buf_len == 16 {
                let b = self.buf;
                self.block(&b, 1);
                self.buf_len = 0;
            }
        }
        while data.len() >= 16 {
            self.block(data[..16].try_into().unwrap(), 1);
            data = &data[16..];
        }
        self.buf[..data.len()].copy_from_slice(data);
        self.buf_len = data.len();
    }

    pub fn finish(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let mut b = [0u8; 16];
            b[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            b[self.buf_len] = 1;
            self.block(&b, 0);
        }
        // Full carry, then conditionally subtract p = 2^130 - 5.
        let mut h = self.h;
        let mut c = h[1] >> 26;
        h[1] &= 0x3ff_ffff;
        h[2] += c;
        c = h[2] >> 26;
        h[2] &= 0x3ff_ffff;
        h[3] += c;
        c = h[3] >> 26;
        h[3] &= 0x3ff_ffff;
        h[4] += c;
        c = h[4] >> 26;
        h[4] &= 0x3ff_ffff;
        h[0] += c * 5;
        c = h[0] >> 26;
        h[0] &= 0x3ff_ffff;
        h[1] += c;
        let mut g = [0u32; 5];
        g[0] = h[0].wrapping_add(5);
        c = g[0] >> 26;
        g[0] &= 0x3ff_ffff;
        for i in 1..4 {
            g[i] = h[i].wrapping_add(c);
            c = g[i] >> 26;
            g[i] &= 0x3ff_ffff;
        }
        g[4] = h[4].wrapping_add(c).wrapping_sub(1 << 26);
        let mask = (g[4] >> 31).wrapping_sub(1); // all ones if h >= p
        for i in 0..5 {
            h[i] = (h[i] & !mask) | (g[i] & mask);
        }
        let w0 = h[0] | (h[1] << 26);
        let w1 = (h[1] >> 6) | (h[2] << 20);
        let w2 = (h[2] >> 12) | (h[3] << 14);
        let w3 = (h[3] >> 18) | (h[4] << 8);
        let mut f: u64 = w0 as u64 + self.pad[0] as u64;
        let o0 = f as u32;
        f = w1 as u64 + self.pad[1] as u64 + (f >> 32);
        let o1 = f as u32;
        f = w2 as u64 + self.pad[2] as u64 + (f >> 32);
        let o2 = f as u32;
        f = w3 as u64 + self.pad[3] as u64 + (f >> 32);
        let o3 = f as u32;
        let mut out = [0u8; 16];
        for (i, w) in [o0, o1, o2, o3].iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

fn aead_tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[..32]);
    let mut p = Poly1305::new(&otk);
    let pad = |n: usize| (16 - n % 16) % 16;
    p.update(aad);
    p.update(&[0u8; 16][..pad(aad.len())]);
    p.update(ct);
    p.update(&[0u8; 16][..pad(ct.len())]);
    p.update(&(aad.len() as u64).to_le_bytes());
    p.update(&(ct.len() as u64).to_le_bytes());
    p.finish()
}

/// Encrypts in place and appends the 16-byte tag.
pub fn seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut Vec<u8>) {
    chacha20_xor(key, 1, nonce, data);
    let tag = aead_tag(key, nonce, aad, data);
    data.extend_from_slice(&tag);
}

/// Verifies and decrypts in place (tag removed). False on forgery.
pub fn open(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut Vec<u8>) -> bool {
    if data.len() < 16 {
        return false;
    }
    let tag_pos = data.len() - 16;
    let tag = aead_tag(key, nonce, aad, &data[..tag_pos]);
    if !crate::ct_eq(&tag, &data[tag_pos..]) {
        return false;
    }
    data.truncate(tag_pos);
    chacha20_xor(key, 1, nonce, data);
    true
}
