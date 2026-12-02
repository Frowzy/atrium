//! Intel gigabit Ethernet controllers of the "igb" family, written from
//! Intel's public datasheets (82576, I210, I225/I226): one receive and one
//! transmit queue with advanced descriptors, MSI-X.
#![no_std]

pub mod desc;
#[cfg(target_os = "none")]
mod driver;
#[cfg(target_os = "none")]
pub use driver::*;

#[cfg(test)]
mod tests;
