//! Atrium's system images and A/B boot: the signed image format, the boot
//! control block with its slot-choosing policy, and GPT. Shared by
//! Ignition (which chooses and verifies), vaultd (which owns the disk at
//! run time and marks a boot good) and the dev tool (which builds disks).
//! No hardware access here, so it is all tested on the host.
#![no_std]

extern crate alloc;

pub mod bcb;
pub mod crc32;
pub mod gpt;
pub mod image;

#[cfg(test)]
mod tests;
