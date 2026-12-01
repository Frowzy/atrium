//! virtio-blk (VIRTIO 1.2 §5.2): synchronous sector I/O for user-space servers.

use crate::{Buf, Device, Queue};
use alloc::string::String;
use rt::{DmaBuffer, Error, Handle, Result};

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
pub const F_FLUSH: u64 = 1 << 9;
const DATA_OFF: usize = 4096;
/// Largest transfer per request.
pub const MAX_IO: usize = 128 * 1024;

pub struct Blk {
    device: Device,
    queue: Queue,
    irq: Handle,
    dma: DmaBuffer,
    pub sectors: u64,
    pub can_flush: bool,
}

impl Blk {
    pub fn open(pci: Handle) -> Result<Blk> {
        let device = Device::open(pci)?;
        let features = device.negotiate(F_FLUSH)?;
        let irq = rt::pci::irq(pci, 0)?;
        let queue = device.setup_queue(0, 16, 0)?;
        let dma = DmaBuffer::new(DATA_OFF + MAX_IO)?;
        let sectors = device.config_u64(0);
        device.driver_ok();
        Ok(Blk { device, queue, irq, dma, sectors, can_flush: features & F_FLUSH != 0 })
    }

    /// Runs one request; `len` bytes of data at DATA_OFF move in `dir`.
    fn request(&mut self, ty: u32, sector: u64, len: usize, device_writes: bool) -> Result<()> {
        let buf = self.dma.slice();
        buf[0..4].copy_from_slice(&ty.to_le_bytes());
        buf[4..8].fill(0);
        buf[8..16].copy_from_slice(&sector.to_le_bytes());
        buf[16] = 0xFF;
        let p = self.dma.phys;
        let mut chain = [Buf { phys: p, len: 16, device_writes: false }; 3];
        let mut n = 1;
        if len > 0 {
            chain[n] = Buf { phys: p + DATA_OFF as u64, len: len as u32, device_writes };
            n += 1;
        }
        chain[n] = Buf { phys: p + 16, len: 1, device_writes: true };
        n += 1;
        self.queue.push(&chain[..n]).ok_or(Error::NoMemory)?;
        self.queue.notify();
        loop {
            if self.queue.pop_used().is_some() {
                break;
            }
            rt::wait(&[self.irq], Some(1_000_000))?;
            rt::irq_ack(self.irq)?;
            self.device.isr();
        }
        match self.dma.slice()[16] {
            0 => Ok(()),
            2 => Err(Error::NotSupported),
            _ => Err(Error::Other(-100)),
        }
    }

    pub fn read(&mut self, sector: u64, out: &mut [u8]) -> Result<()> {
        for (i, chunk) in out.chunks_mut(MAX_IO).enumerate() {
            self.request(T_IN, sector + (i * MAX_IO / 512) as u64, chunk.len(), true)?;
            chunk.copy_from_slice(&self.dma.slice()[DATA_OFF..DATA_OFF + chunk.len()]);
        }
        Ok(())
    }

    pub fn write(&mut self, sector: u64, data: &[u8]) -> Result<()> {
        for (i, chunk) in data.chunks(MAX_IO).enumerate() {
            self.dma.slice()[DATA_OFF..DATA_OFF + chunk.len()].copy_from_slice(chunk);
            self.request(T_OUT, sector + (i * MAX_IO / 512) as u64, chunk.len(), false)?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.can_flush { self.request(T_FLUSH, 0, 0, false) } else { Ok(()) }
    }

    /// The device serial number (QEMU's `serial=` property).
    pub fn id(&mut self) -> String {
        if self.request(T_GET_ID, 0, 20, true).is_err() {
            return String::new();
        }
        let raw = &self.dma.slice()[DATA_OFF..DATA_OFF + 20];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(20);
        String::from_utf8_lossy(&raw[..end]).into_owned()
    }
}
