//! Virtio 1.x over PCI (modern transport) with split virtqueues, written
//! from the OASIS VIRTIO 1.2 specification. Runs in user space: the device
//! arrives as a capability, its BARs as memory objects, its MSI-X vectors as
//! interrupt handles.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};
use rt::{DmaBuffer, Error, Handle, Result, pci};

pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;
pub const STATUS_FAILED: u8 = 128;

pub const F_VERSION_1: u64 = 1 << 32;

const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;

// Common configuration register offsets.
const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0C;
const CONFIG_MSIX_VECTOR: usize = 0x10;
const DEVICE_STATUS: usize = 0x14;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
const QUEUE_MSIX_VECTOR: usize = 0x1A;
const QUEUE_ENABLE: usize = 0x1C;
const QUEUE_NOTIFY_OFF: usize = 0x1E;
const QUEUE_DESC: usize = 0x20;
const QUEUE_DRIVER: usize = 0x28;
const QUEUE_DEVICE: usize = 0x30;

pub const NO_VECTOR: u16 = 0xFFFF;

#[derive(Clone, Copy)]
struct Region {
    base: *mut u8,
    len: usize,
}

impl Region {
    fn r8(&self, off: usize) -> u8 {
        assert!(off < self.len);
        unsafe { read_volatile(self.base.add(off)) }
    }
    fn r16(&self, off: usize) -> u16 {
        assert!(off + 2 <= self.len);
        unsafe { read_volatile(self.base.add(off) as *const u16) }
    }
    fn r32(&self, off: usize) -> u32 {
        assert!(off + 4 <= self.len);
        unsafe { read_volatile(self.base.add(off) as *const u32) }
    }
    fn w8(&self, off: usize, v: u8) {
        assert!(off < self.len);
        unsafe { write_volatile(self.base.add(off), v) }
    }
    fn w16(&self, off: usize, v: u16) {
        assert!(off + 2 <= self.len);
        unsafe { write_volatile(self.base.add(off) as *mut u16, v) }
    }
    fn w32(&self, off: usize, v: u32) {
        assert!(off + 4 <= self.len);
        unsafe { write_volatile(self.base.add(off) as *mut u32, v) }
    }
    fn w64(&self, off: usize, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32);
    }
}

pub struct Device {
    pub pci: Handle,
    common: Region,
    device_cfg: Option<Region>,
    notify: Region,
    notify_multiplier: u32,
    isr: Option<Region>,
}

impl Device {
    /// Finds the virtio capabilities and maps the BAR windows they point at.
    pub fn open(pci_dev: Handle) -> Result<Device> {
        let mut bars: [Option<(*mut u8, u64)>; 6] = [None; 6];
        let mut map_bar = |i: u8| -> Result<(*mut u8, u64)> {
            if let Some(b) = bars[i as usize] {
                return Ok(b);
            }
            let (mem, size) = pci::bar(pci_dev, i)?;
            let (addr, _) = rt::mem_map(mem)?;
            bars[i as usize] = Some((addr, size));
            Ok((addr, size))
        };
        let (mut common, mut device_cfg, mut notify, mut isr) = (None, None, None, None);
        let mut multiplier = 0;
        let status = pci::read(pci_dev, 0x06, 2)?;
        if status & (1 << 4) == 0 {
            return Err(Error::NotSupported);
        }
        let mut ptr = (pci::read(pci_dev, 0x34, 1)? & 0xFC) as u16;
        let mut guard = 0;
        while ptr != 0 && guard < 48 {
            let id = pci::read(pci_dev, ptr, 1)?;
            if id == 0x09 {
                let cfg_type = pci::read(pci_dev, ptr + 3, 1)? as u8;
                let bar = pci::read(pci_dev, ptr + 4, 1)? as u8;
                let offset = pci::read(pci_dev, ptr + 8, 4)? as usize;
                let length = pci::read(pci_dev, ptr + 12, 4)? as usize;
                if bar < 6 && matches!(cfg_type, CAP_COMMON | CAP_NOTIFY | CAP_ISR | CAP_DEVICE) {
                    let (base, size) = map_bar(bar)?;
                    if offset + length > size as usize {
                        return Err(Error::InvalidArgs);
                    }
                    let region = Region { base: unsafe { base.add(offset) }, len: length };
                    match cfg_type {
                        CAP_COMMON => common = common.or(Some(region)),
                        CAP_NOTIFY => {
                            if notify.is_none() {
                                multiplier = pci::read(pci_dev, ptr + 16, 4)?;
                                notify = Some(region);
                            }
                        }
                        CAP_ISR => isr = isr.or(Some(region)),
                        _ => device_cfg = device_cfg.or(Some(region)),
                    }
                }
            }
            ptr = (pci::read(pci_dev, ptr + 1, 1)? & 0xFC) as u16;
            guard += 1;
        }
        Ok(Device {
            pci: pci_dev,
            common: common.ok_or(Error::NotSupported)?,
            device_cfg,
            notify: notify.ok_or(Error::NotSupported)?,
            notify_multiplier: multiplier,
            isr,
        })
    }

    pub fn status(&self) -> u8 {
        self.common.r8(DEVICE_STATUS)
    }

    fn set_status(&self, s: u8) {
        self.common.w8(DEVICE_STATUS, s);
    }

    /// Reset, acknowledge, and negotiate `wanted` features (VERSION_1 is
    /// always required). Returns the accepted feature set.
    pub fn negotiate(&self, wanted: u64) -> Result<u64> {
        self.set_status(0);
        for _ in 0..1_000_000 {
            if self.status() == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        self.set_status(STATUS_ACKNOWLEDGE);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        self.common.w32(DEVICE_FEATURE_SELECT, 0);
        let lo = self.common.r32(DEVICE_FEATURE) as u64;
        self.common.w32(DEVICE_FEATURE_SELECT, 1);
        let hi = self.common.r32(DEVICE_FEATURE) as u64;
        let offered = hi << 32 | lo;
        if offered & F_VERSION_1 == 0 {
            self.set_status(STATUS_FAILED);
            return Err(Error::NotSupported);
        }
        let accepted = offered & (wanted | F_VERSION_1);
        self.common.w32(DRIVER_FEATURE_SELECT, 0);
        self.common.w32(DRIVER_FEATURE, accepted as u32);
        self.common.w32(DRIVER_FEATURE_SELECT, 1);
        self.common.w32(DRIVER_FEATURE, (accepted >> 32) as u32);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        if self.status() & STATUS_FEATURES_OK == 0 {
            self.set_status(STATUS_FAILED);
            return Err(Error::NotSupported);
        }
        self.common.w16(CONFIG_MSIX_VECTOR, NO_VECTOR);
        Ok(accepted)
    }

    /// Sets up queue `index` with up to `max_size` entries, interrupting on
    /// MSI-X entry `vector`.
    pub fn setup_queue(&self, index: u16, max_size: u16, vector: u16) -> Result<Queue> {
        self.common.w16(QUEUE_SELECT, index);
        let device_max = self.common.r16(QUEUE_SIZE);
        if device_max == 0 {
            return Err(Error::NotFound);
        }
        let size = device_max.min(max_size).max(1);
        let size = 1u16 << (15 - size.leading_zeros()); // power of two
        self.common.w16(QUEUE_SIZE, size);

        let n = size as usize;
        let desc_bytes = 16 * n;
        let avail_off = desc_bytes;
        let used_off = (avail_off + 6 + 2 * n).div_ceil(4) * 4;
        let total = used_off + 6 + 8 * n;
        let mem = DmaBuffer::new(total)?;
        mem.slice().fill(0);

        self.common.w64(QUEUE_DESC, mem.phys);
        self.common.w64(QUEUE_DRIVER, mem.phys + avail_off as u64);
        self.common.w64(QUEUE_DEVICE, mem.phys + used_off as u64);
        self.common.w16(QUEUE_MSIX_VECTOR, vector);
        if vector != NO_VECTOR && self.common.r16(QUEUE_MSIX_VECTOR) != vector {
            return Err(Error::NotSupported);
        }
        let notify_off = self.common.r16(QUEUE_NOTIFY_OFF) as usize * self.notify_multiplier as usize;
        if notify_off + 2 > self.notify.len {
            return Err(Error::InvalidArgs);
        }
        self.common.w16(QUEUE_ENABLE, 1);
        Ok(Queue {
            index,
            size,
            mem,
            avail_off,
            used_off,
            notify: unsafe { self.notify.base.add(notify_off) as *mut u16 },
            free: (0..size).rev().collect(),
            avail_idx: 0,
            last_used: 0,
        })
    }

    pub fn driver_ok(&self) {
        self.set_status(self.status() | STATUS_DRIVER_OK);
    }

    pub fn config_u8(&self, off: usize) -> u8 {
        self.device_cfg.map_or(0, |r| r.r8(off))
    }
    pub fn config_u16(&self, off: usize) -> u16 {
        self.device_cfg.map_or(0, |r| r.r16(off))
    }
    pub fn config_u32(&self, off: usize) -> u32 {
        self.device_cfg.map_or(0, |r| r.r32(off))
    }
    pub fn config_u64(&self, off: usize) -> u64 {
        self.config_u32(off) as u64 | (self.config_u32(off + 4) as u64) << 32
    }
    pub fn config_write_u8(&self, off: usize, v: u8) {
        if let Some(r) = self.device_cfg {
            r.w8(off, v);
        }
    }

    /// Reads (and thereby clears) the legacy ISR status.
    pub fn isr(&self) -> u8 {
        self.isr.map_or(0, |r| r.r8(0))
    }
}

pub mod blk;

/// A split virtqueue.
pub struct Queue {
    pub index: u16,
    pub size: u16,
    mem: DmaBuffer,
    avail_off: usize,
    used_off: usize,
    notify: *mut u16,
    free: Vec<u16>,
    avail_idx: u16,
    last_used: u16,
}

pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;

/// One buffer in a descriptor chain: (bus address, length, device writes it).
#[derive(Clone, Copy)]
pub struct Buf {
    pub phys: u64,
    pub len: u32,
    pub device_writes: bool,
}

impl Queue {
    fn base(&self) -> *mut u8 {
        self.mem.virt
    }

    fn write_desc(&self, i: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let d = unsafe { self.base().add(16 * i as usize) };
        unsafe {
            write_volatile(d as *mut u64, addr);
            write_volatile(d.add(8) as *mut u32, len);
            write_volatile(d.add(12) as *mut u16, flags);
            write_volatile(d.add(14) as *mut u16, next);
        }
    }

    fn desc_next(&self, i: u16) -> (u16, u16) {
        let d = unsafe { self.base().add(16 * i as usize) };
        unsafe { (read_volatile(d.add(12) as *const u16), read_volatile(d.add(14) as *const u16)) }
    }

    pub fn free_slots(&self) -> usize {
        self.free.len()
    }

    /// Makes a chain of buffers available to the device; returns the head id.
    pub fn push(&mut self, bufs: &[Buf]) -> Option<u16> {
        if bufs.is_empty() || bufs.len() > self.free.len() {
            return None;
        }
        let ids: Vec<u16> = (0..bufs.len()).map(|_| self.free.pop().unwrap()).collect();
        for (k, b) in bufs.iter().enumerate() {
            let mut flags = if b.device_writes { DESC_WRITE } else { 0 };
            let next = if k + 1 < ids.len() {
                flags |= DESC_NEXT;
                ids[k + 1]
            } else {
                0
            };
            self.write_desc(ids[k], b.phys, b.len, flags, next);
        }
        let head = ids[0];
        let ring = unsafe { self.base().add(self.avail_off) };
        let slot = (self.avail_idx % self.size) as usize;
        unsafe { write_volatile(ring.add(4 + 2 * slot) as *mut u16, head) };
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        unsafe { write_volatile(ring.add(2) as *mut u16, self.avail_idx) };
        fence(Ordering::SeqCst);
        Some(head)
    }

    pub fn notify(&self) {
        unsafe { write_volatile(self.notify, self.index) };
    }

    /// Takes the next completed chain: (head id, bytes written by device).
    pub fn pop_used(&mut self) -> Option<(u16, u32)> {
        let used = unsafe { self.base().add(self.used_off) };
        fence(Ordering::SeqCst);
        let idx = unsafe { read_volatile(used.add(2) as *const u16) };
        if idx == self.last_used {
            return None;
        }
        let slot = (self.last_used % self.size) as usize;
        let e = unsafe { used.add(4 + 8 * slot) };
        let (id, len) = unsafe { (read_volatile(e as *const u32) as u16, read_volatile(e.add(4) as *const u32)) };
        self.last_used = self.last_used.wrapping_add(1);
        // Return the chain to the free list.
        let mut i = id;
        loop {
            self.free.push(i);
            let (flags, next) = self.desc_next(i);
            if flags & DESC_NEXT == 0 {
                break;
            }
            i = next;
        }
        Some((id, len))
    }
}
