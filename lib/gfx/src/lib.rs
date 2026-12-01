//! Glass, stage A: CPU rendering primitives for Atrium.
//!
//! Everything here is integer and fixed-point arithmetic, because kernel and
//! M0 user-space code are built without floating point. Pixels are stored as
//! `0x00RRGGBB` in a `u32`; the display layer converts to the panel's format.
#![no_std]

extern crate alloc;

pub mod font;
mod glyphs;
pub mod png;
mod trig;

use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rgb(pub u32);

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Rgb((r as u32) << 16 | (g as u32) << 8 | b as u32)
    }
    pub const fn r(self) -> u32 {
        (self.0 >> 16) & 0xff
    }
    pub const fn g(self) -> u32 {
        (self.0 >> 8) & 0xff
    }
    pub const fn b(self) -> u32 {
        self.0 & 0xff
    }
    /// `self` drawn over `under` with coverage `alpha` (0..=255).
    #[inline]
    pub fn over(self, under: Rgb, alpha: u32) -> Rgb {
        if alpha >= 255 {
            return self;
        }
        if alpha == 0 {
            return under;
        }
        let inv = 255 - alpha;
        let ch = |s: u32, d: u32| div255(s * alpha + d * inv);
        Rgb(ch(self.r(), under.r()) << 16 | ch(self.g(), under.g()) << 8 | ch(self.b(), under.b()))
    }
}

/// Exact `x / 255` (rounded) for `x <= 255 * 255`.
#[inline]
fn div255(x: u32) -> u32 {
    let x = x + 128;
    (x + (x >> 8)) >> 8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }
    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    pub fn inset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w - 2 * dx, self.h - 2 * dy)
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }
}

/// An 8-bit coverage bitmap (glyphs, icons).
#[derive(Clone, Debug, Default)]
pub struct Mask {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

/// A mutable view of a pixel buffer with a clip rectangle.
pub struct Surface<'a> {
    buf: &'a mut [u32],
    width: i32,
    height: i32,
    stride: usize,
    clip: Rect,
}

impl<'a> Surface<'a> {
    pub fn new(buf: &'a mut [u32], width: usize, height: usize, stride: usize) -> Self {
        assert!(stride >= width && buf.len() >= stride * height.saturating_sub(1) + width);
        let clip = Rect::new(0, 0, width as i32, height as i32);
        Surface { buf, width: width as i32, height: height as i32, stride, clip }
    }

    pub fn width(&self) -> i32 {
        self.width
    }
    pub fn height(&self) -> i32 {
        self.height
    }
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = r.intersect(&self.bounds());
    }
    pub fn reset_clip(&mut self) {
        self.clip = self.bounds();
    }
    pub fn pixels(&self) -> &[u32] {
        self.buf
    }
    pub fn stride(&self) -> usize {
        self.stride
    }

    #[inline]
    fn idx(&self, x: i32, y: i32) -> usize {
        y as usize * self.stride + x as usize
    }

    #[inline]
    fn in_clip(&self, x: i32, y: i32) -> bool {
        x >= self.clip.x && y >= self.clip.y && x < self.clip.right() && y < self.clip.bottom()
    }

    pub fn get(&self, x: i32, y: i32) -> Rgb {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return Rgb(0);
        }
        Rgb(self.buf[self.idx(x, y)])
    }

    pub fn fill(&mut self, c: Rgb) {
        let r = self.clip;
        self.fill_rect(r, c);
    }

    pub fn fill_rect(&mut self, r: Rect, c: Rgb) {
        let r = r.intersect(&self.clip);
        for y in r.y..r.bottom() {
            let start = self.idx(r.x, y);
            self.buf[start..start + r.w as usize].fill(c.0);
        }
    }

    #[inline]
    pub fn blend(&mut self, x: i32, y: i32, c: Rgb, alpha: u32) {
        if alpha == 0 || !self.in_clip(x, y) {
            return;
        }
        let i = self.idx(x, y);
        self.buf[i] = c.over(Rgb(self.buf[i]), alpha).0;
    }

    /// Filled rectangle with anti-aliased rounded corners.
    pub fn fill_round_rect(&mut self, r: Rect, radius: i32, c: Rgb) {
        let radius = radius.clamp(0, r.w.min(r.h) / 2);
        if radius == 0 {
            return self.fill_rect(r, c);
        }
        let area = r.intersect(&self.clip);
        for y in area.y..area.bottom() {
            let in_band = y < r.y + radius || y >= r.bottom() - radius;
            if !in_band {
                let row = Rect::new(area.x, y, area.w, 1);
                self.fill_rect(row, c);
                continue;
            }
            for x in area.x..area.right() {
                let cov = round_rect_coverage(&r, radius, x, y);
                self.blend(x, y, c, cov);
            }
        }
    }

    /// A rounded-rectangle outline `width` pixels thick, drawn inside `r`.
    pub fn stroke_round_rect(&mut self, r: Rect, radius: i32, width: i32, c: Rgb) {
        let inner = r.inset(width, width);
        let inner_radius = (radius - width).max(0);
        let area = r.intersect(&self.clip);
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let outer = round_rect_coverage(&r, radius, x, y);
                if outer == 0 {
                    continue;
                }
                let hole = if inner.is_empty() { 0 } else { round_rect_coverage(&inner, inner_radius, x, y) };
                self.blend(x, y, c, outer.saturating_sub(hole));
            }
        }
    }

    /// Draws a coverage mask in color `c` with its top-left at (x, y).
    pub fn draw_mask(&mut self, x: i32, y: i32, m: &Mask, c: Rgb) {
        let target = Rect::new(x, y, m.w as i32, m.h as i32).intersect(&self.clip);
        for py in target.y..target.bottom() {
            let my = (py - y) as usize;
            let row = &m.data[my * m.w..(my + 1) * m.w];
            for px in target.x..target.right() {
                let a = row[(px - x) as usize] as u32;
                if a != 0 {
                    let i = self.idx(px, py);
                    self.buf[i] = c.over(Rgb(self.buf[i]), a).0;
                }
            }
        }
    }

    /// Filled, anti-aliased circle.
    pub fn fill_circle(&mut self, cx: i32, cy: i32, radius: i32, c: Rgb) {
        let r = Rect::new(cx - radius, cy - radius, radius * 2, radius * 2);
        self.fill_round_rect(r, radius, c);
    }
}

/// Coverage (0..=255) of pixel (x, y) by a rounded rectangle.
fn round_rect_coverage(r: &Rect, radius: i32, x: i32, y: i32) -> u32 {
    if x < r.x || y < r.y || x >= r.right() || y >= r.bottom() {
        return 0;
    }
    // Pixel centre in 1/256 px, relative to the nearest corner circle centre.
    let px = (x as i64) * 256 + 128;
    let py = (y as i64) * 256 + 128;
    let rad = radius as i64 * 256;
    let left = r.x as i64 * 256 + rad;
    let right = r.right() as i64 * 256 - rad;
    let top = r.y as i64 * 256 + rad;
    let bottom = r.bottom() as i64 * 256 - rad;
    let dx = if px < left { left - px } else if px > right { px - right } else { 0 };
    let dy = if py < top { top - py } else if py > bottom { py - bottom } else { 0 };
    if dx == 0 || dy == 0 {
        return 255;
    }
    let d = isqrt((dx * dx + dy * dy) as u64) as i64;
    let cov = (rad + 128 - d).clamp(0, 256);
    (cov * 255 / 256) as u32
}

/// Integer square root (floor).
pub fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let bits = 64 - n.leading_zeros();
    let mut x = 1u64 << bits.div_ceil(2);
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isqrt_exact() {
        for n in 0..10_000u64 {
            let r = isqrt(n);
            assert!(r * r <= n && (r + 1) * (r + 1) > n, "n={n} r={r}");
        }
        assert_eq!(isqrt(u64::MAX), 4_294_967_295);
    }

    #[test]
    fn blending_endpoints() {
        let a = Rgb::new(10, 20, 30);
        let b = Rgb::new(200, 100, 50);
        assert_eq!(a.over(b, 255), a);
        assert_eq!(a.over(b, 0), b);
        let mid = a.over(b, 128);
        assert!(mid.r() > 100 && mid.r() < 110);
    }

    #[test]
    fn rounded_rect_is_filled_inside_and_soft_at_corners() {
        let mut buf = alloc::vec![0u32; 40 * 40];
        let mut s = Surface::new(&mut buf, 40, 40, 40);
        s.fill_round_rect(Rect::new(5, 5, 30, 30), 8, Rgb(0xffffff));
        assert_eq!(s.get(20, 20), Rgb(0xffffff));
        assert_eq!(s.get(5, 5), Rgb(0));
        let corner = s.get(7, 7);
        assert!(corner.0 != 0 && corner.0 != 0xffffff, "corner should be partially covered");
    }
}
