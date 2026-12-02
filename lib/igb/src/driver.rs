//! The controller: reset, one receive and one transmit queue, MSI-X
//! (82576 datasheet §4.5 "Initialization", §7.1 and §7.2; I210/I225 keep
//! the same queue-0 registers).

use crate::desc::{self, BUFFER, Family};
use core::ptr::{read_volatile, write_volatile};
use rt::{DmaBuffer, Handle, pci};

const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const CTRL_EXT: usize = 0x0018;
const MDIC: usize = 0x0020;
const ICR: usize = 0x00C0;
const IMS: usize = 0x00D0;
const IMC: usize = 0x00D8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const GPIE: usize = 0x1514;
const EIMS: usize = 0x1524;
const EIMC: usize = 0x1528;
const EIAC: usize = 0x152C;
const EIAM: usize = 0x1530;
const EICR: usize = 0x1580;
const IVAR0: usize = 0x1700;
const IVAR_MISC: usize = 0x1740;
const MTA: usize = 0x5200;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;
const RDBAL: usize = 0xC000;
const RDBAH: usize = 0xC004;
const RDLEN: usize = 0xC008;
const SRRCTL: usize = 0xC00C;
const RDH: usize = 0xC010;
const RDT: usize = 0xC018;
const RXDCTL: usize = 0xC028;
const TDBAL: usize = 0xE000;
const TDBAH: usize = 0xE004;
const TDLEN: usize = 0xE008;
const TDH: usize = 0xE010;
const TDT: usize = 0xE018;
const TXDCTL: usize = 0xE028;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;
const STATUS_LU: u32 = 1 << 1;
const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;
const QUEUE_ENABLE: u32 = 1 << 25;
const ICR_LSC: u32 = 1 << 2;

pub const RX_DESCS: usize = 256;
pub const TX_DESCS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotIgb,
    Sys,
    Timeout,
    NoMac,
}

impl From<rt::Error> for Error {
    fn from(_: rt::Error) -> Self {
        Error::Sys
    }
}

pub struct Igb {
    regs: *mut u8,
    pub name: &'static str,
    pub family: Family,
    pub emulated: bool,
    pub mac: [u8; 6],
    pub irq: Handle,
    rx_ring: DmaBuffer,
    rx_bufs: DmaBuffer,
    rx_next: usize,
    tx_ring: DmaBuffer,
    tx_bufs: DmaBuffer,
    tx_tail: usize,
    tx_clean: usize,
}

impl Igb {
    fn r(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn w(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }
    fn wait(&self, us: u64, mut done: impl FnMut(&Self) -> bool) -> Result<(), Error> {
        let start = rt::now_us();
        while !done(self) {
            if rt::now_us() - start > us {
                return Err(Error::Timeout);
            }
            rt::yield_now();
        }
        Ok(())
    }
    fn desc(ring: &DmaBuffer, i: usize) -> [u8; 16] {
        let p = unsafe { ring.virt.add(i * 16) } as *const u32;
        let mut d = [0u8; 16];
        for k in 0..4 {
            d[k * 4..k * 4 + 4].copy_from_slice(&unsafe { read_volatile(p.add(k)) }.to_le_bytes());
        }
        d
    }
    fn set_desc(ring: &DmaBuffer, i: usize, d: [u8; 16]) {
        let p = unsafe { ring.virt.add(i * 16) } as *mut u32;
        for k in 0..4 {
            unsafe { write_volatile(p.add(k), u32::from_le_bytes(d[k * 4..k * 4 + 4].try_into().unwrap())) };
        }
    }

    pub fn open(dev: Handle) -> Result<Igb, Error> {
        let (vendor, device, _, _) = pci::info(dev)?;
        let (name, family, emulated) = match (vendor, desc::model(device)) {
            (0x8086, Some(m)) => m,
            _ => return Err(Error::NotIgb),
        };
        let (bar, _) = pci::bar(dev, 0)?;
        let (regs, _) = rt::mem_map(bar)?;
        let alloc = |n: usize| -> Result<DmaBuffer, Error> {
            let b = DmaBuffer::new(n)?;
            b.slice().fill(0);
            Ok(b)
        };
        let mut nic = Igb {
            regs,
            name,
            family,
            emulated,
            mac: [0; 6],
            irq: pci::irq(dev, 0)?,
            rx_ring: alloc(RX_DESCS * 16)?,
            rx_bufs: alloc(RX_DESCS * BUFFER)?,
            rx_next: 0,
            tx_ring: alloc(TX_DESCS * 16)?,
            tx_bufs: alloc(TX_DESCS * BUFFER)?,
            tx_tail: 0,
            tx_clean: 0,
        };
        // Quiet, reset, quiet again (the reset re-enables nothing).
        nic.w(IMC, u32::MAX);
        nic.w(EIMC, u32::MAX);
        nic.w(CTRL, nic.r(CTRL) | CTRL_RST);
        rt::sleep_us(10_000);
        nic.wait(1_000_000, |n| n.r(CTRL) & CTRL_RST == 0)?;
        nic.w(IMC, u32::MAX);
        nic.w(EIMC, u32::MAX);
        let _ = nic.r(ICR);
        // The address the NVM loaded into receive address 0.
        nic.mac = desc::mac_from(nic.r(RAL0), nic.r(RAH0)).ok_or(Error::NoMac)?;
        nic.w(CTRL_EXT, nic.r(CTRL_EXT) | CTRL_EXT_DRV_LOAD);
        nic.w(CTRL, nic.r(CTRL) | CTRL_SLU);
        // I225's PHY is reached differently (its own registers); its
        // autonegotiation is on after reset, so only the others need this.
        if family != Family::I225 {
            nic.restart_autoneg()?;
        }
        for i in 0..128 {
            nic.w(MTA + i * 4, 0);
        }

        // MSI-X: one vector (0) for receive, transmit and link changes.
        nic.w(GPIE, 1 << 0 | 1 << 4 | 1 << 30 | 1 << 31); // NSICR, multiple MSI-X, EIAME, PBA
        nic.w(IVAR0, 0x80 | 0x80 << 8); // rx queue 0 and tx queue 0 → vector 0
        nic.w(IVAR_MISC, 0x80 << 8); // other causes → vector 0
        nic.w(EIAC, 1);
        nic.w(EIAM, 1);

        // Receive queue 0: advanced one-buffer descriptors, 2 KiB buffers.
        nic.w(RXDCTL, 0);
        let (rp, tp) = (nic.rx_ring.phys, nic.tx_ring.phys);
        nic.w(RDBAL, rp as u32);
        nic.w(RDBAH, (rp >> 32) as u32);
        nic.w(RDLEN, (RX_DESCS * 16) as u32);
        nic.w(SRRCTL, (BUFFER / 1024) as u32 | 1 << 25 | 1 << 31); // DESCTYPE advanced one-buffer, drop when full
        nic.w(RDH, 0);
        nic.w(RDT, 0);
        for i in 0..RX_DESCS {
            Self::set_desc(&nic.rx_ring, i, desc::rx_read(nic.rx_bufs.phys + (i * BUFFER) as u64));
        }
        nic.w(RXDCTL, QUEUE_ENABLE | 1 << 16); // WTHRESH 1: write back each descriptor
        nic.wait(100_000, |n| n.r(RXDCTL) & QUEUE_ENABLE != 0)?;
        nic.w(RDT, (RX_DESCS - 1) as u32);
        // Enable, broadcasts, strip the CRC; buffer size comes from SRRCTL.
        nic.w(RCTL, 1 << 1 | 1 << 15 | 1 << 26);

        // Transmit queue 0.
        nic.w(TXDCTL, 0);
        nic.w(TDBAL, tp as u32);
        nic.w(TDBAH, (tp >> 32) as u32);
        nic.w(TDLEN, (TX_DESCS * 16) as u32);
        nic.w(TDH, 0);
        nic.w(TDT, 0);
        nic.w(TXDCTL, QUEUE_ENABLE | 1 << 16);
        nic.wait(100_000, |n| n.r(TXDCTL) & QUEUE_ENABLE != 0)?;
        nic.w(TCTL, 1 << 1 | 1 << 3 | 0x0F << 4 | 0x3F << 12); // enable, pad short frames, collision threshold/distance

        nic.w(IMS, ICR_LSC);
        nic.w(EIMS, 1);
        Ok(nic)
    }

    /// Reads a PHY register over MDIC (PHY address 1).
    fn phy_read(&self, reg: u32) -> Result<u16, Error> {
        self.w(MDIC, reg << 16 | 1 << 21 | 0b10 << 26);
        self.wait(10_000, |n| n.r(MDIC) & (1 << 28) != 0)?;
        let v = self.r(MDIC);
        if v & (1 << 30) != 0 {
            return Err(Error::Timeout);
        }
        Ok(v as u16)
    }

    fn phy_write(&self, reg: u32, value: u16) -> Result<(), Error> {
        self.w(MDIC, value as u32 | reg << 16 | 1 << 21 | 0b01 << 26);
        self.wait(10_000, |n| n.r(MDIC) & (1 << 28) != 0)
    }

    /// Copper: turn autonegotiation on and restart it (PHY control
    /// register 0, bits 12 and 9), as after any reset.
    fn restart_autoneg(&self) -> Result<(), Error> {
        let bmcr = self.phy_read(0)?;
        self.phy_write(0, (bmcr | 1 << 12 | 1 << 9) & !(1 << 11)) // and not powered down
    }

    pub fn link_up(&self) -> bool {
        self.r(STATUS) & STATUS_LU != 0
    }

    pub fn speed_mbps(&self) -> u32 {
        desc::speed_mbps(self.r(STATUS), self.family)
    }

    /// Waits up to `us` for the link (autonegotiation takes a few seconds on copper).
    pub fn wait_link(&self, us: u64) -> bool {
        self.wait(us, |n| n.link_up()).is_ok()
    }

    /// After an interrupt: read (and so clear) the causes; re-enable the vector.
    pub fn ack(&self) {
        let _ = self.r(EICR);
        let _ = self.r(ICR);
        self.w(EIMS, 1);
    }

    /// Hands every received frame to `f`, then gives the buffers back.
    pub fn receive(&mut self, mut f: impl FnMut(&[u8])) -> usize {
        let mut n = 0;
        loop {
            let i = self.rx_next;
            let Some(r) = desc::rx_done(&Self::desc(&self.rx_ring, i)) else { break };
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            if r.end_of_packet && !r.error && r.len <= BUFFER {
                let at = i * BUFFER;
                f(&self.rx_bufs.slice()[at..at + r.len]);
            }
            Self::set_desc(&self.rx_ring, i, desc::rx_read(self.rx_bufs.phys + (i * BUFFER) as u64));
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.w(RDT, i as u32);
            self.rx_next = (i + 1) % RX_DESCS;
            n += 1;
        }
        n
    }

    /// Frees transmit slots the hardware has finished with.
    fn reclaim(&mut self) {
        while self.tx_clean != self.tx_tail && desc::tx_done(&Self::desc(&self.tx_ring, self.tx_clean)) {
            self.tx_clean = (self.tx_clean + 1) % TX_DESCS;
        }
    }

    /// Queues one frame; false if the ring is full (try again later).
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        let next = (self.tx_tail + 1) % TX_DESCS;
        if next == self.tx_clean || frame.len() > BUFFER {
            return false;
        }
        let i = self.tx_tail;
        let at = i * BUFFER;
        self.tx_bufs.slice()[at..at + frame.len()].copy_from_slice(frame);
        Self::set_desc(&self.tx_ring, i, desc::tx_data(self.tx_bufs.phys + at as u64, frame.len()));
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.tx_tail = next;
        self.w(TDT, next as u32);
        true
    }
}
