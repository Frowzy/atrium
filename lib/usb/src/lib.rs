//! USB, written from the USB 2.0 (including chapter 11, hubs) and 3.x specifications, the HID 1.11 and
//! HID Usage Tables documents, the Mass Storage Bulk-Only Transport 1.0 spec,
//! SCSI (SPC/SBC) and the eXtensible Host Controller Interface 1.2 spec.
//!
//! Everything here is plain data and logic, with no hardware access, so it is
//! tested on the host. The controller driver (servers/usbd) does the I/O.
#![no_std]

extern crate alloc;

pub mod bot;
pub mod ctx;
pub mod desc;
pub mod hid;
pub mod hub;
pub mod ring;
pub mod setup;
pub mod trb;

#[cfg(test)]
mod tests;
