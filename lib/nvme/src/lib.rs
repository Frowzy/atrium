//! A minimal NVMe driver, written from the NVM Express base specification:
//! controller reset, an admin queue, Identify Namespace, one I/O queue pair,
//! and read/write/flush with PRP lists. Completions are polled; the Vault
//! issues one command at a time, so interrupts would buy nothing yet.
#![no_std]

extern crate alloc;

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};
use rt::{DmaBuffer, Handle, pci};

pub const SECTOR: usize = 512;
/// Largest transfer per command: 32 pages through one PRP list.
pub const MAX_IO: usize = 128 * 1024;
const PAGE: usize = 4096;
const QSIZE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotNvme,
    Timeout,
    /// A command failed: (status code type, status code).
    Status(u8, u8),
    /// Only 512-byte logical blocks are supported.
    BlockSize(usize),
    Range,
    Sys,
}

impl From<rt::Error> for Error {
    fn from(_: rt::Error) -> Self {
        Error::Sys
    }
}

/// A submission/completion queue pair.
struct Queue {
    sq: DmaBuffer,
    cq: DmaBuffer,
    tail: usize,
    head: usize,
    phase: bool,
    /// Doorbell offsets (submission tail, completion head).
    sq_bell: usize,
    cq_bell: usize,
}

pub struct Nvme {
    regs: *mut u8,
    admin: Queue,
    io: Queue,
    /// Bounce buffer and its PRP list.
    data: DmaBuffer,
    prp: DmaBuffer,
    nsid: u32,
    pub sectors: u64,
    pub serial: alloc::string::String,
    cid: u16,
}

impl Queue {
    fn new(qid: usize, stride: usize) -> Result<Queue, Error> {
        let sq = DmaBuffer::new(QSIZE * 64)?;
        let cq = DmaBuffer::new(QSIZE * 16)?;
        unsafe {
            core::ptr::write_bytes(sq.virt, 0, QSIZE * 64);
            core::ptr::write_bytes(cq.virt, 0, QSIZE * 16);
        }
        Ok(Queue { sq, cq, tail: 0, head: 0, phase: true, sq_bell: 0x1000 + (2 * qid) * stride, cq_bell: 0x1000 + (2 * qid + 1) * stride })
    }
}

impl Nvme {
    fn r32(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn r64(&self, off: usize) -> u64 {
        self.r32(off) as u64 | (self.r32(off + 4) as u64) << 32
    }
    fn w32(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }
    fn w64(&self, off: usize, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32);
    }

    /// Waits until CSTS.RDY equals `ready` (CAP.TO is in 500 ms units).
    fn wait_ready(&self, ready: bool, timeout_ms: u64) -> Result<(), Error> {
        let start = rt::now_us();
        while (self.r32(0x1C) & 1 != 0) != ready {
            if self.r32(0x1C) & 2 != 0 {
                return Err(Error::Status(0xFF, 0xFF)); // controller fatal status
            }
            if rt::now_us() - start > timeout_ms * 1000 {
                return Err(Error::Timeout);
            }
            rt::yield_now();
        }
        Ok(())
    }

    pub fn open(pci_dev: Handle) -> Result<Nvme, Error> {
        let (_, _, class, subclass) = pci::info(pci_dev)?;
        if (class, subclass) != (0x01, 0x08) {
            return Err(Error::NotNvme);
        }
        let (bar, _) = pci::bar(pci_dev, 0)?;
        let (regs, _) = rt::mem_map(bar)?;
        let cap = unsafe { read_volatile(regs as *const u64) };
        let stride = 4usize << ((cap >> 32) & 0xF);
        let timeout_ms = ((cap >> 24) & 0xFF).max(1) * 500;
        let mut n = Nvme {
            regs,
            admin: Queue::new(0, stride)?,
            io: Queue::new(1, stride)?,
            data: DmaBuffer::new(MAX_IO)?,
            prp: DmaBuffer::new(PAGE)?,
            nsid: 1,
            sectors: 0,
            serial: alloc::string::String::new(),
            cid: 0,
        };
        // Reset, then point the controller at the admin queues and enable it.
        n.w32(0x14, n.r32(0x14) & !1);
        n.wait_ready(false, timeout_ms)?;
        n.w32(0x24, ((QSIZE as u32 - 1) << 16) | (QSIZE as u32 - 1));
        n.w64(0x28, n.admin.sq.phys);
        n.w64(0x30, n.admin.cq.phys);
        // NVM command set, 4 KiB pages, 64-byte SQ entries, 16-byte CQ entries.
        n.w32(0x14, (6 << 16) | (4 << 20) | 1);
        n.wait_ready(true, timeout_ms)?;
        let _ = n.r64(0x00);

        // Identify Controller (serial number) and Namespace 1 (size, block size).
        n.admin_cmd(0x06, 0, n.data.phys, [1, 0, 0, 0, 0, 0])?;
        let id = unsafe { core::slice::from_raw_parts(n.data.virt, 4096) };
        n.serial = core::str::from_utf8(&id[4..24]).unwrap_or("").trim().into();
        n.admin_cmd(0x06, 1, n.data.phys, [0, 0, 0, 0, 0, 0])?;
        let ns = unsafe { core::slice::from_raw_parts(n.data.virt, 4096) };
        n.sectors = u64::from_le_bytes(ns[0..8].try_into().unwrap());
        let flbas = (ns[26] & 0xF) as usize;
        let lbads = ns[128 + 4 * flbas + 2];
        let block = 1usize << lbads;
        if block != SECTOR {
            return Err(Error::BlockSize(block));
        }
        // One I/O queue pair: completion queue 1, then submission queue 1.
        n.admin_cmd(0x05, 0, n.io.cq.phys, [((QSIZE as u32 - 1) << 16) | 1, 1, 0, 0, 0, 0])?;
        n.admin_cmd(0x01, 0, n.io.sq.phys, [((QSIZE as u32 - 1) << 16) | 1, (1 << 16) | 1, 0, 0, 0, 0])?;
        Ok(n)
    }

    /// Submits one command on `q` and polls for its completion.
    fn submit(&mut self, io: bool, opcode: u8, nsid: u32, prp1: u64, prp2: u64, cdw: [u32; 6]) -> Result<(), Error> {
        self.cid = self.cid.wrapping_add(1);
        let cid = self.cid;
        let regs = self.regs;
        let q = if io { &mut self.io } else { &mut self.admin };
        let mut e = [0u32; 16];
        e[0] = opcode as u32 | (cid as u32) << 16;
        e[1] = nsid;
        e[6] = prp1 as u32;
        e[7] = (prp1 >> 32) as u32;
        e[8] = prp2 as u32;
        e[9] = (prp2 >> 32) as u32;
        e[10..16].copy_from_slice(&cdw);
        unsafe {
            let slot = q.sq.virt.add(q.tail * 64) as *mut u32;
            for (i, w) in e.iter().enumerate() {
                write_volatile(slot.add(i), *w);
            }
        }
        q.tail = (q.tail + 1) % QSIZE;
        fence(Ordering::SeqCst);
        unsafe { write_volatile(regs.add(q.sq_bell) as *mut u32, q.tail as u32) };
        let start = rt::now_us();
        loop {
            let entry = unsafe { q.cq.virt.add(q.head * 16) as *const u32 };
            let dw3 = unsafe { read_volatile(entry.add(3)) };
            if ((dw3 >> 16) & 1 != 0) == q.phase {
                fence(Ordering::SeqCst);
                q.head = (q.head + 1) % QSIZE;
                if q.head == 0 {
                    q.phase = !q.phase;
                }
                unsafe { write_volatile(regs.add(q.cq_bell) as *mut u32, q.head as u32) };
                let status = (dw3 >> 17) & 0x7FFF;
                if dw3 & 0xFFFF != cid as u32 {
                    continue; // not ours (should not happen with one in flight)
                }
                return if status == 0 { Ok(()) } else { Err(Error::Status(((status >> 8) & 7) as u8, status as u8)) };
            }
            if rt::now_us() - start > 10_000_000 {
                return Err(Error::Timeout);
            }
            core::hint::spin_loop();
        }
    }

    fn admin_cmd(&mut self, opcode: u8, nsid: u32, prp1: u64, cdw: [u32; 6]) -> Result<(), Error> {
        self.submit(false, opcode, nsid, prp1, 0, cdw)
    }

    /// One read or write through the bounce buffer (at most MAX_IO bytes).
    fn rw(&mut self, write: bool, sector: u64, len: usize) -> Result<(), Error> {
        let blocks = len.div_ceil(SECTOR);
        if blocks == 0 {
            return Ok(());
        }
        if sector + blocks as u64 > self.sectors {
            return Err(Error::Range);
        }
        let pages = len.div_ceil(PAGE);
        let prp1 = self.data.phys;
        let prp2 = match pages {
            1 => 0,
            2 => self.data.phys + PAGE as u64,
            _ => {
                let list = self.prp.virt as *mut u64;
                for i in 1..pages {
                    unsafe { write_volatile(list.add(i - 1), self.data.phys + (i * PAGE) as u64) };
                }
                self.prp.phys
            }
        };
        let opcode = if write { 0x01 } else { 0x02 };
        self.submit(true, opcode, self.nsid, prp1, prp2, [sector as u32, (sector >> 32) as u32, blocks as u32 - 1, 0, 0, 0])
    }

    pub fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        for (i, chunk) in buf.chunks_mut(MAX_IO).enumerate() {
            self.rw(false, sector + (i * MAX_IO / SECTOR) as u64, chunk.len())?;
            unsafe { core::ptr::copy_nonoverlapping(self.data.virt, chunk.as_mut_ptr(), chunk.len()) };
        }
        Ok(())
    }

    pub fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
        for (i, chunk) in buf.chunks(MAX_IO).enumerate() {
            unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), self.data.virt, chunk.len()) };
            self.rw(true, sector + (i * MAX_IO / SECTOR) as u64, chunk.len())?;
        }
        Ok(())
    }

    /// Makes written data durable (the volatile write cache, if any).
    pub fn flush(&mut self) -> Result<(), Error> {
        self.submit(true, 0x00, self.nsid, 0, 0, [0; 6])
    }
}
