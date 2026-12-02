//! A PS/2 keyboard behind an i8042 controller: how most laptops wire their
//! built-in keyboard (through the embedded controller's i8042 emulation).
//! Ports 0x60 (data) and 0x64 (status/command); keys arrive on IRQ 1. The
//! controller translates the keyboard's codes to Scan Code Set 1.

use rt::{Handle, io};

const STATUS_OUT_FULL: u8 = 1 << 0;
const STATUS_IN_FULL: u8 = 1 << 1;
const STATUS_AUX: u8 = 1 << 5;

const CFG_IRQ1: u8 = 1 << 0;
const CFG_IRQ12: u8 = 1 << 1;
const CFG_CLOCK1_OFF: u8 = 1 << 4;
const CFG_TRANSLATE: u8 = 1 << 6;

pub struct Ps2 {
    data: Handle,
    cmd: Handle,
    pub irq: Handle,
    decoder: ps2::Decoder,
}

pub enum Error {
    Io(rt::Error),
    /// The controller or keyboard didn't answer.
    Silent(&'static str),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "port access failed: {e:?}"),
            Error::Silent(what) => f.write_str(what),
        }
    }
}

impl From<rt::Error> for Error {
    fn from(e: rt::Error) -> Self {
        Error::Io(e)
    }
}

impl Ps2 {
    fn status(&self) -> Result<u8, Error> {
        Ok(io::inb(self.cmd, 0)?)
    }
    fn wait(&self, ready: impl Fn(u8) -> bool, what: &'static str) -> Result<(), Error> {
        let start = rt::now_us();
        while !ready(self.status()?) {
            if rt::now_us() - start > 500_000 {
                return Err(Error::Silent(what));
            }
            rt::yield_now();
        }
        Ok(())
    }
    fn command(&self, c: u8) -> Result<(), Error> {
        self.wait(|s| s & STATUS_IN_FULL == 0, "the controller isn't taking commands")?;
        Ok(io::outb(self.cmd, 0, c)?)
    }
    fn write(&self, b: u8) -> Result<(), Error> {
        self.wait(|s| s & STATUS_IN_FULL == 0, "the controller isn't taking data")?;
        Ok(io::outb(self.data, 0, b)?)
    }
    fn read(&self, what: &'static str) -> Result<u8, Error> {
        self.wait(|s| s & STATUS_OUT_FULL != 0, what)?;
        Ok(io::inb(self.data, 0)?)
    }
    /// A keyboard command, answered with ACK (0xFA); resent on 0xFE.
    fn keyboard(&self, c: u8) -> Result<(), Error> {
        for _ in 0..3 {
            self.write(c)?;
            match self.read("the keyboard didn't answer")? {
                0xFA => return Ok(()),
                0xFE => continue,
                _ => {}
            }
        }
        Err(Error::Silent("the keyboard refused a command"))
    }

    pub fn open(data: Handle, cmd: Handle, irq: Handle) -> Result<Ps2, Error> {
        let p = Ps2 { data, cmd, irq, decoder: ps2::Decoder::default() };
        // Quiet both ports and empty the output buffer.
        p.command(0xAD)?;
        p.command(0xA7)?;
        while p.status()? & STATUS_OUT_FULL != 0 {
            io::inb(p.data, 0)?;
        }
        // Configuration: no interrupts while we set up; translation on.
        p.command(0x20)?;
        let cfg = p.read("the controller didn't report its configuration")?;
        let quiet = (cfg & !(CFG_IRQ1 | CFG_IRQ12 | CFG_CLOCK1_OFF)) | CFG_TRANSLATE;
        p.command(0x60)?;
        p.write(quiet)?;
        p.command(0xAE)?; // enable the keyboard port
        // The firmware has already started the keyboard, and a reset is slow
        // on some; it's reset only if it doesn't answer.
        if p.start_keyboard().is_err() {
            p.reset_keyboard()?;
            p.start_keyboard()?;
        }
        // Now interrupts for the keyboard port.
        p.command(0x60)?;
        p.write(quiet | CFG_IRQ1)?;
        let _ = rt::irq_ack(p.irq);
        Ok(p)
    }

    /// Scanning off, Scan Code Set 2 (which the controller translates to
    /// Set 1; a keyboard that won't switch is left as it is), scanning on.
    fn start_keyboard(&self) -> Result<(), Error> {
        self.keyboard(0xF5)?;
        let _ = self.keyboard(0xF0).and_then(|_| self.keyboard(0x02));
        self.keyboard(0xF4)
    }

    /// Reset: ACK, then 0xAA when the keyboard's self-test passes.
    fn reset_keyboard(&self) -> Result<(), Error> {
        self.keyboard(0xFF)?;
        let start = rt::now_us();
        loop {
            match self.read("the keyboard didn't finish its self-test")? {
                0xAA => return Ok(()),
                _ if rt::now_us() - start < 1_000_000 => {}
                _ => return Err(Error::Silent("the keyboard failed its self-test")),
            }
        }
    }

    /// Everything the controller has: (Linux key code, value) per key.
    pub fn service(&mut self, mut key: impl FnMut(u16, u32)) -> rt::Result<()> {
        rt::irq_ack(self.irq)?;
        loop {
            let s = io::inb(self.cmd, 0)?;
            if s & STATUS_OUT_FULL == 0 {
                return Ok(());
            }
            let b = io::inb(self.data, 0)?;
            if s & STATUS_AUX != 0 {
                continue; // the mouse port (off for now)
            }
            if let Some((code, value)) = self.decoder.feed(b) {
                key(code, value);
            }
        }
    }
}
