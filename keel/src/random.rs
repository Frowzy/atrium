//! Kernel random numbers: hardware entropy (RDSEED/RDRAND) mixed with TSC
//! jitter through a SplitMix-style finaliser. User space builds its own
//! cryptographic DRBG on top of this seed source.

use core::sync::atomic::{AtomicU64, Ordering};

static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub fn next() -> u64 {
    let hw = x86::hardware_random().unwrap_or(0);
    let s = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    mix(s ^ hw ^ x86::rdtsc().rotate_left(29))
}

pub fn has_hardware_entropy() -> bool {
    x86::hardware_random().is_some()
}
