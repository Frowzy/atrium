//! The boot framebuffer: a back buffer in RAM, presented to the panel.

use crate::mem::paging::{Cache, map_mmio};
use alloc::vec::Vec;
use bootinfo::{Framebuffer, pixel_format};
use core::sync::atomic::{AtomicU64, Ordering};

pub struct Display {
    fb: Framebuffer,
    virt: u64,
    pub back: Vec<u32>,
}

/// Framebuffer details for the panic path, which must not allocate.
static PANIC_FB: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

impl Display {
    pub fn new(fb: Framebuffer) -> Self {
        let virt = map_mmio(fb.phys_base, fb.size.max(fb.stride as u64 * fb.height as u64 * 4), Cache::WriteCombining);
        PANIC_FB[0].store(virt, Ordering::Relaxed);
        PANIC_FB[1].store(fb.width as u64, Ordering::Relaxed);
        PANIC_FB[2].store(fb.height as u64, Ordering::Relaxed);
        PANIC_FB[3].store(fb.stride as u64, Ordering::Relaxed);
        Display { fb, virt, back: alloc::vec![0u32; fb.width as usize * fb.height as usize] }
    }

    pub fn width(&self) -> usize {
        self.fb.width as usize
    }
    pub fn height(&self) -> usize {
        self.fb.height as usize
    }
    pub fn info(&self) -> &Framebuffer {
        &self.fb
    }

    pub fn surface(&mut self) -> gfx::Surface<'_> {
        let (w, h) = (self.width(), self.height());
        gfx::Surface::new(&mut self.back, w, h, w)
    }

    /// Copies rows `[y0, y1)` of the back buffer to the screen.
    pub fn present_rows(&self, y0: usize, y1: usize) {
        let (w, stride) = (self.width(), self.fb.stride as usize);
        let base = self.virt as *mut u32;
        let swap = self.fb.format == pixel_format::RGBX;
        for y in y0..y1.min(self.height()) {
            let src = &self.back[y * w..(y + 1) * w];
            let dst = unsafe { base.add(y * stride) };
            if swap {
                for (x, &p) in src.iter().enumerate() {
                    let q = (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16) & 0xFF;
                    unsafe { dst.add(x).write_volatile(q) };
                }
            } else {
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), dst, w) };
            }
        }
    }

    pub fn present(&self) {
        self.present_rows(0, self.height());
    }
}

/// Paints a red band across the bottom of the screen (panic indicator).
pub fn panic_band() {
    let base = PANIC_FB[0].load(Ordering::Relaxed) as *mut u32;
    if base.is_null() {
        return;
    }
    let (w, h, stride) = (
        PANIC_FB[1].load(Ordering::Relaxed) as usize,
        PANIC_FB[2].load(Ordering::Relaxed) as usize,
        PANIC_FB[3].load(Ordering::Relaxed) as usize,
    );
    let band = (h / 18).max(24);
    for y in h - band..h {
        for x in 0..w {
            unsafe { base.add(y * stride + x).write_volatile(0x00B3261E) };
        }
    }
}
