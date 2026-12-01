//! AES-128/256 encryption (FIPS 197) and AES-GCM (NIST SP 800-38D).
//!
//! Block encryption uses AES-NI when the CPU has it. The portable fallback
//! and the key schedule compute the S-box arithmetically (inversion in
//! GF(2^8) plus the affine map), so no secret ever indexes a table. GHASH is
//! a masked, constant-time carry-less multiply.

use alloc::vec::Vec;
use core::arch::asm;

/// x * y in GF(2^8) with the AES polynomial, constant time.
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        p ^= a & 0u8.wrapping_sub(b & 1);
        let hi = a >> 7;
        a = (a << 1) ^ (0x1b & 0u8.wrapping_sub(hi));
        b >>= 1;
    }
    p
}

/// The AES S-box, computed (x^254 then the affine transform).
fn sbox(x: u8) -> u8 {
    let x2 = gf_mul(x, x);
    let x4 = gf_mul(x2, x2);
    let x8 = gf_mul(x4, x4);
    let x16 = gf_mul(x8, x8);
    let x32 = gf_mul(x16, x16);
    let x64 = gf_mul(x32, x32);
    let x128 = gf_mul(x64, x64);
    let inv = gf_mul(gf_mul(gf_mul(x2, x4), gf_mul(x8, x16)), gf_mul(gf_mul(x32, x64), x128));
    inv ^ inv.rotate_left(1) ^ inv.rotate_left(2) ^ inv.rotate_left(3) ^ inv.rotate_left(4) ^ 0x63
}

pub fn has_aesni() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let ecx: u32;
        unsafe {
            asm!("mov {t}, rbx", "cpuid", "mov rbx, {t}", t = out(reg) _, inout("eax") 1u32 => _,
                 inout("ecx") 0u32 => ecx, out("edx") _, options(nostack, preserves_flags));
        }
        ecx & (1 << 25) != 0
    }
}

#[derive(Clone)]
pub struct Aes {
    rk: [u8; 240],
    rounds: usize,
    ni: bool,
}

impl Aes {
    /// AES-128 or AES-256 depending on the key length.
    pub fn new(key: &[u8]) -> Option<Aes> {
        let (nk, rounds) = match key.len() {
            16 => (4, 10),
            32 => (8, 14),
            _ => return None,
        };
        let total = 4 * (rounds + 1);
        let mut w = [[0u8; 4]; 60];
        for i in 0..nk {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        let mut rcon = 1u8;
        for i in nk..total {
            let mut t = w[i - 1];
            if i % nk == 0 {
                t = [sbox(t[1]) ^ rcon, sbox(t[2]), sbox(t[3]), sbox(t[0])];
                rcon = gf_mul(rcon, 2);
            } else if nk > 6 && i % nk == 4 {
                t = t.map(sbox);
            }
            for j in 0..4 {
                w[i][j] = w[i - nk][j] ^ t[j];
            }
        }
        let mut rk = [0u8; 240];
        for i in 0..total {
            rk[4 * i..4 * i + 4].copy_from_slice(&w[i]);
        }
        Some(Aes { rk, rounds, ni: has_aesni() })
    }

    /// Forces the portable implementation (for cross-checking in tests).
    pub fn portable(mut self) -> Self {
        self.ni = false;
        self
    }

    /// Encrypts whole 16-byte blocks in place (ECB on each block).
    pub fn encrypt_blocks(&self, data: &mut [u8]) {
        assert!(data.len() % 16 == 0);
        if self.ni {
            unsafe { aesni_blocks(self.rk.as_ptr(), self.rounds, data.as_mut_ptr(), data.len() / 16) };
        } else {
            for block in data.chunks_mut(16) {
                self.portable_block(block.try_into().unwrap());
            }
        }
    }

    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        self.encrypt_blocks(block);
    }

    fn portable_block(&self, s: &mut [u8; 16]) {
        let add = |s: &mut [u8; 16], r: usize| {
            for i in 0..16 {
                s[i] ^= self.rk[16 * r + i];
            }
        };
        add(s, 0);
        for round in 1..=self.rounds {
            for b in s.iter_mut() {
                *b = sbox(*b);
            }
            // ShiftRows: row r rotates left by r (state is column-major).
            let t = *s;
            for c in 0..4 {
                for r in 0..4 {
                    s[4 * c + r] = t[4 * ((c + r) % 4) + r];
                }
            }
            if round != self.rounds {
                for c in 0..4 {
                    let col = [s[4 * c], s[4 * c + 1], s[4 * c + 2], s[4 * c + 3]];
                    let x2 = col.map(|v| gf_mul(v, 2));
                    s[4 * c] = x2[0] ^ x2[1] ^ col[1] ^ col[2] ^ col[3];
                    s[4 * c + 1] = col[0] ^ x2[1] ^ x2[2] ^ col[2] ^ col[3];
                    s[4 * c + 2] = col[0] ^ col[1] ^ x2[2] ^ x2[3] ^ col[3];
                    s[4 * c + 3] = x2[0] ^ col[0] ^ col[1] ^ col[2] ^ x2[3];
                }
            }
            add(s, round);
        }
    }
}

/// AES-NI encryption of `n` blocks. XMM0/XMM1 are saved and restored inside
/// the block, so this works both with and without SSE in the compiler's ABI.
unsafe fn aesni_blocks(rk: *const u8, rounds: usize, data: *mut u8, n: usize) {
    let mut save = [0u8; 32];
    unsafe {
        asm!(
            "movdqu [{save}], xmm0",
            "movdqu [{save} + 16], xmm1",
            "2:",
            "test {n}, {n}",
            "jz 5f",
            "movdqu xmm0, [{data}]",
            "movdqu xmm1, [{rk}]",
            "pxor xmm0, xmm1",
            "mov {i}, 1",
            "3:",
            "cmp {i}, {rounds}",
            "jae 4f",
            "mov {off}, {i}",
            "shl {off}, 4",
            "movdqu xmm1, [{rk} + {off}]",
            "aesenc xmm0, xmm1",
            "inc {i}",
            "jmp 3b",
            "4:",
            "mov {off}, {rounds}",
            "shl {off}, 4",
            "movdqu xmm1, [{rk} + {off}]",
            "aesenclast xmm0, xmm1",
            "movdqu [{data}], xmm0",
            "add {data}, 16",
            "dec {n}",
            "jmp 2b",
            "5:",
            "movdqu xmm0, [{save}]",
            "movdqu xmm1, [{save} + 16]",
            save = in(reg) save.as_mut_ptr(),
            rk = in(reg) rk,
            rounds = in(reg) rounds,
            data = inout(reg) data => _,
            n = inout(reg) n => _,
            i = out(reg) _,
            off = out(reg) _,
            options(nostack),
        );
    }
}

/// GF(2^128) multiply in GCM's bit order, constant time.
fn gmul(x: u128, h: u128) -> u128 {
    let mut z = 0u128;
    let mut v = h;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        z ^= v & 0u128.wrapping_sub(bit);
        let lsb = v & 1;
        v = (v >> 1) ^ ((0xE1u128 << 120) & 0u128.wrapping_sub(lsb));
    }
    z
}

#[derive(Clone)]
pub struct AesGcm {
    aes: Aes,
    h: u128,
}

impl AesGcm {
    pub fn new(key: &[u8]) -> Option<AesGcm> {
        let aes = Aes::new(key)?;
        let mut zero = [0u8; 16];
        aes.encrypt_block(&mut zero);
        Some(AesGcm { aes, h: u128::from_be_bytes(zero) })
    }

    pub fn portable(mut self) -> Self {
        self.aes = self.aes.portable();
        self
    }

    fn ghash(&self, aad: &[u8], ct: &[u8]) -> u128 {
        let mut x = 0u128;
        for part in [aad, ct] {
            for chunk in part.chunks(16) {
                let mut b = [0u8; 16];
                b[..chunk.len()].copy_from_slice(chunk);
                x = gmul(x ^ u128::from_be_bytes(b), self.h);
            }
        }
        let lens = ((aad.len() as u128 * 8) << 64) | (ct.len() as u128 * 8);
        gmul(x ^ lens, self.h)
    }

    fn ctr(&self, nonce: &[u8; 12], data: &mut [u8]) {
        let blocks = data.len().div_ceil(16);
        let mut ks = alloc::vec![0u8; blocks * 16];
        for (i, b) in ks.chunks_mut(16).enumerate() {
            b[..12].copy_from_slice(nonce);
            b[12..].copy_from_slice(&(i as u32 + 2).to_be_bytes());
        }
        self.aes.encrypt_blocks(&mut ks);
        for (d, k) in data.iter_mut().zip(ks.iter()) {
            *d ^= k;
        }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(nonce);
        j0[15] = 1;
        self.aes.encrypt_block(&mut j0);
        (self.ghash(aad, ct) ^ u128::from_be_bytes(j0)).to_be_bytes()
    }

    /// Encrypts in place and appends the 16-byte tag.
    pub fn seal(&self, nonce: &[u8; 12], aad: &[u8], data: &mut Vec<u8>) {
        self.ctr(nonce, data);
        let t = self.tag(nonce, aad, data);
        data.extend_from_slice(&t);
    }

    /// Verifies and decrypts in place (tag removed). False on forgery.
    pub fn open(&self, nonce: &[u8; 12], aad: &[u8], data: &mut Vec<u8>) -> bool {
        if data.len() < 16 {
            return false;
        }
        let n = data.len() - 16;
        let t = self.tag(nonce, aad, &data[..n]);
        if !crate::ct_eq(&t, &data[n..]) {
            return false;
        }
        data.truncate(n);
        self.ctr(nonce, data);
        true
    }
}
