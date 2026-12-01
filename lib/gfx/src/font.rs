//! Rasterizer for Atrium Mono stroke glyphs.
//!
//! Glyph programs (see `glyphs.rs`) are parsed into capsules (line segments
//! with round caps), discs and polygons, then rendered per pixel size with
//! analytic distance-based anti-aliasing in 1/256-pixel fixed point.
//! Rendered glyphs are cached as coverage masks.

use crate::glyphs;
use crate::trig::{ONE, cos_deg, sin_deg};
use crate::{Mask, Rgb, Surface, isqrt};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Glyph cell in design units.
const CELL_W: i64 = 10;
const CELL_H: i64 = 20;
/// Baseline in design units from the top of the cell.
const BASELINE: i64 = 15;
/// Design coordinates are parsed in hundredths of a unit.
const CENTI: i64 = 100;
/// Arc flattening step in degrees.
const ARC_STEP: i32 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Weight {
    Light,
    Regular,
    Bold,
}

impl Weight {
    /// Half the stroke width, in centi-units.
    fn half_width(self) -> i64 {
        match self {
            Weight::Light => 56,
            Weight::Regular => 72,
            Weight::Bold => 98,
        }
    }
}

/// A primitive in centi-units.
#[derive(Clone, Debug)]
enum Prim {
    /// Capsule from a to b with half-width `r` (`r == 0` means "the stroke").
    Seg { ax: i64, ay: i64, bx: i64, by: i64, r: i64 },
    Poly(Vec<(i64, i64)>),
}

fn parse_centi(s: &str) -> i64 {
    let (neg, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let mut v: i64 = 0;
    for c in int.bytes() {
        v = v * 10 + (c.wrapping_sub(b'0') as i64 % 10);
    }
    v *= CENTI;
    let mut scale = CENTI / 10;
    for c in frac.bytes().take(2) {
        v += (c.wrapping_sub(b'0') as i64 % 10) * scale;
        scale /= 10;
    }
    if neg { -v } else { v }
}

fn numbers(args: &str, out: &mut [i64]) -> usize {
    let mut n = 0;
    for part in args.split(',') {
        if n == out.len() || part.is_empty() {
            break;
        }
        out[n] = parse_centi(part);
        n += 1;
    }
    n
}

/// Parses a glyph program into primitives.
fn parse(src: &str, prims: &mut Vec<Prim>) {
    let mut cur = (0i64, 0i64);
    let mut cmd = b'M';
    for token in src.split_ascii_whitespace() {
        let (c, args) = match token.as_bytes()[0] {
            b'A'..=b'Z' => (token.as_bytes()[0], &token[1..]),
            _ => (cmd, token),
        };
        let mut v = [0i64; 6];
        let n = numbers(args, &mut v);
        match c {
            b'M' if n >= 2 => cur = (v[0], v[1]),
            b'L' if n >= 2 => {
                prims.push(Prim::Seg { ax: cur.0, ay: cur.1, bx: v[0], by: v[1], r: 0 });
                cur = (v[0], v[1]);
            }
            b'D' if n >= 2 => {
                let r = if n >= 3 { v[2] } else { -1 };
                prims.push(Prim::Seg { ax: v[0], ay: v[1], bx: v[0], by: v[1], r });
                cur = (v[0], v[1]);
            }
            b'A' if n >= 6 => {
                let (cx, cy, rx, ry) = (v[0], v[1], v[2], v[3]);
                let a0 = (v[4] / CENTI) as i32;
                let a1 = (v[5] / CENTI) as i32;
                let point = |a: i32| (cx + rx * cos_deg(a) / ONE, cy + ry * sin_deg(a) / ONE);
                let dir = if a1 >= a0 { 1 } else { -1 };
                let mut a = a0;
                let mut prev = point(a);
                loop {
                    let next_a = if (a1 - a) * dir > ARC_STEP { a + dir * ARC_STEP } else { a1 };
                    let p = point(next_a);
                    prims.push(Prim::Seg { ax: prev.0, ay: prev.1, bx: p.0, by: p.1, r: 0 });
                    prev = p;
                    a = next_a;
                    if a == a1 {
                        break;
                    }
                }
                cur = prev;
            }
            b'P' if n >= 2 => {
                if c != cmd || !matches!(prims.last(), Some(Prim::Poly(_))) || token.as_bytes()[0] == b'P' {
                    prims.push(Prim::Poly(Vec::new()));
                }
                if let Some(Prim::Poly(points)) = prims.last_mut() {
                    points.push((v[0], v[1]));
                }
            }
            _ => {}
        }
        cmd = c;
    }
}

/// Glyph program(s) for a character: the base glyph plus an optional mark.
fn programs(c: char) -> Option<(&'static str, Option<&'static str>)> {
    if let Some(src) = glyphs::glyph(c) {
        return Some((src, None));
    }
    let (base, m) = glyphs::decompose(c)?;
    let src = glyphs::glyph(base)?;
    let upper = base.is_uppercase();
    Some((src, Some(glyphs::mark(m, upper))))
}

/// Whether Atrium Mono can draw `c` (otherwise a placeholder box is drawn).
pub fn has_glyph(c: char) -> bool {
    programs(c).is_some()
}

const MISSING: &str = "M2,4.5 L8,4.5 L8,15 L2,15 L2,4.5";

pub struct Font {
    cell_h: i64,
    weight: Weight,
    pad: i64,
    cache: BTreeMap<char, Mask>,
}

impl Font {
    /// A font whose cell is `cell_h` pixels tall (and `cell_h / 2` wide).
    pub fn new(cell_h: u32, weight: Weight) -> Self {
        let cell_h = (cell_h as i64).max(8);
        let pad = (cell_h / 8).max(2);
        Font { cell_h, weight, pad, cache: BTreeMap::new() }
    }

    pub fn cell_height(&self) -> i32 {
        self.cell_h as i32
    }

    pub fn advance(&self) -> i32 {
        (self.cell_h * CELL_W / CELL_H) as i32
    }

    /// Distance from the top of the cell to the baseline, in pixels.
    pub fn baseline(&self) -> i32 {
        (self.cell_h * BASELINE / CELL_H) as i32
    }

    pub fn text_width(&self, text: &str) -> i32 {
        text.chars().count() as i32 * self.advance()
    }

    /// Centi-units to 1/256 pixel.
    fn to_fp(&self, centi: i64) -> i64 {
        centi * self.cell_h * 256 / (CELL_H * CENTI)
    }

    fn rasterize(&self, c: char) -> Mask {
        let mut prims = Vec::new();
        match programs(c) {
            Some((base, mark)) => {
                parse(base, &mut prims);
                if let Some(m) = mark {
                    parse(m, &mut prims);
                }
            }
            None => parse(MISSING, &mut prims),
        }
        let stroke = self.to_fp(self.weight.half_width()).max(140);
        let pad = self.pad;
        let w = (self.cell_h * CELL_W / CELL_H + 2 * pad) as usize;
        let h = (self.cell_h + 2 * pad) as usize;
        let mut data = alloc::vec![0u8; w * h];
        let off = pad * 256;

        for prim in &prims {
            match prim {
                Prim::Seg { ax, ay, bx, by, r } => {
                    let a = (self.to_fp(*ax) + off, self.to_fp(*ay) + off);
                    let b = (self.to_fp(*bx) + off, self.to_fp(*by) + off);
                    let rad = match *r {
                        0 => stroke,
                        r if r < 0 => stroke * 13 / 10,
                        r => self.to_fp(r),
                    };
                    stamp_capsule(&mut data, w, h, a, b, rad);
                }
                Prim::Poly(points) => {
                    let pts: Vec<(i64, i64)> =
                        points.iter().map(|&(x, y)| (self.to_fp(x) + off, self.to_fp(y) + off)).collect();
                    fill_polygon(&mut data, w, h, &pts);
                }
            }
        }
        Mask { w, h, data }
    }

    /// The coverage mask for `c`; its top-left corner sits `pad` pixels up and
    /// left of the cell's top-left corner.
    pub fn glyph(&mut self, c: char) -> &Mask {
        if !self.cache.contains_key(&c) {
            let m = self.rasterize(c);
            self.cache.insert(c, m);
        }
        &self.cache[&c]
    }

    /// Draws one character with its cell's top-left corner at (x, y).
    pub fn draw_char(&mut self, s: &mut Surface, x: i32, y: i32, c: char, color: Rgb) {
        if c == ' ' {
            return;
        }
        let pad = self.pad as i32;
        let m = self.glyph(c);
        s.draw_mask(x - pad, y - pad, m, color);
    }

    /// Draws a single line of text; returns the x after the last character.
    pub fn draw_text(&mut self, s: &mut Surface, x: i32, y: i32, text: &str, color: Rgb) -> i32 {
        let adv = self.advance();
        let mut cx = x;
        for c in text.chars() {
            self.draw_char(s, cx, y, c, color);
            cx += adv;
        }
        cx
    }
}

/// Adds a round-capped segment's coverage to `data` (max-combined).
fn stamp_capsule(data: &mut [u8], w: usize, h: usize, a: (i64, i64), b: (i64, i64), rad: i64) {
    let reach = rad + 256;
    let x0 = ((a.0.min(b.0) - reach) >> 8).max(0);
    let x1 = ((a.0.max(b.0) + reach) >> 8).min(w as i64 - 1);
    let y0 = ((a.1.min(b.1) - reach) >> 8).max(0);
    let y1 = ((a.1.max(b.1) + reach) >> 8).min(h as i64 - 1);
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let inner = (rad - 128).max(0);
    let inner2 = inner * inner;
    let outer2 = (rad + 128) * (rad + 128);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let p = (px * 256 + 128, py * 256 + 128);
            let (qx, qy) = (p.0 - a.0, p.1 - a.1);
            let d2 = if len2 == 0 {
                qx * qx + qy * qy
            } else {
                let t = qx * dx + qy * dy;
                if t <= 0 {
                    qx * qx + qy * qy
                } else if t >= len2 {
                    let (ex, ey) = (p.0 - b.0, p.1 - b.1);
                    ex * ex + ey * ey
                } else {
                    // Perpendicular distance: |q x d|^2 / |d|^2.
                    let cross = qx * dy - qy * dx;
                    ((cross as i128 * cross as i128) / len2 as i128) as i64
                }
            };
            if d2 >= outer2 {
                continue;
            }
            let cov = if d2 <= inner2 {
                255
            } else {
                let d = isqrt(d2 as u64) as i64;
                ((rad + 128 - d).clamp(0, 256) * 255 / 256) as u8
            };
            let i = py as usize * w + px as usize;
            if cov > data[i] {
                data[i] = cov;
            }
        }
    }
}

/// Fills a polygon (even-odd) with 4x4 supersampling, max-combined.
fn fill_polygon(data: &mut [u8], w: usize, h: usize, pts: &[(i64, i64)]) {
    if pts.len() < 3 {
        return;
    }
    let x0 = (pts.iter().map(|p| p.0).min().unwrap_or(0) >> 8).max(0);
    let x1 = (pts.iter().map(|p| p.0).max().unwrap_or(0) >> 8).min(w as i64 - 1);
    let y0 = (pts.iter().map(|p| p.1).min().unwrap_or(0) >> 8).max(0);
    let y1 = (pts.iter().map(|p| p.1).max().unwrap_or(0) >> 8).min(h as i64 - 1);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let mut hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = px * 256 + 32 + sx * 64;
                    let y = py * 256 + 32 + sy * 64;
                    if inside(pts, x, y) {
                        hits += 1;
                    }
                }
            }
            let cov = (hits * 255 / 16) as u8;
            let i = py as usize * w + px as usize;
            if cov > data[i] {
                data[i] = cov;
            }
        }
    }
}

fn inside(pts: &[(i64, i64)], x: i64, y: i64) -> bool {
    let mut odd = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            odd = !odd;
        }
        j = i;
    }
    odd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centi_parsing() {
        assert_eq!(parse_centi("5"), 500);
        assert_eq!(parse_centi("5.4"), 540);
        assert_eq!(parse_centi("-0.25"), -25);
        assert_eq!(parse_centi("12.345"), 1234);
    }

    #[test]
    fn every_printable_ascii_has_a_glyph() {
        for c in ' '..='~' {
            assert!(has_glyph(c), "missing glyph for {c:?}");
        }
    }

    #[test]
    fn glyph_programs_parse_to_something() {
        for c in '!'..='~' {
            let mut prims = Vec::new();
            parse(glyphs::glyph(c).unwrap(), &mut prims);
            assert!(!prims.is_empty(), "empty glyph for {c:?}");
        }
    }

    #[test]
    fn accented_letters_compose() {
        assert!(has_glyph('é') && has_glyph('Ž') && has_glyph('ő'));
        let mut f = Font::new(24, Weight::Regular);
        let e = f.glyph('e').data.iter().map(|&v| v as u32).sum::<u32>();
        let e_acute = f.glyph('é').data.iter().map(|&v| v as u32).sum::<u32>();
        assert!(e_acute > e);
    }

    #[test]
    fn glyphs_have_ink_inside_the_cell() {
        let mut f = Font::new(22, Weight::Regular);
        for c in '!'..='~' {
            let m = f.glyph(c);
            let ink: u32 = m.data.iter().map(|&v| v as u32).sum();
            assert!(ink > 255 * 3, "glyph {c:?} is nearly empty");
        }
    }
}
