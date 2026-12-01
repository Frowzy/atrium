//! Renders an Atrium Mono specimen sheet to a PNG (host only).
use gfx::font::{Font, Weight};
use gfx::{Rgb, Surface};

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "specimen.png".into());
    let (w, h) = (1100usize, 620usize);
    let mut buf = vec![0xF3EEE6u32; w * h];
    let mut s = Surface::new(&mut buf, w, h, w);
    let ink = Rgb(0x2A2521);
    let mut y = 16;
    for (size, weight) in [(16, Weight::Regular), (22, Weight::Regular), (30, Weight::Regular), (30, Weight::Bold), (44, Weight::Light)] {
        let mut f = Font::new(size, weight);
        for line in [
            " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`",
            "abcdefghijklmnopqrstuvwxyz{|}~  Hi, I'm Claude. Atrium M0 Spark.",
            "Zoë café – naïve “quotes” … → ✓ ◆ • €1,284 · Łódź Ærø ß ¿¡ πμΔΣλ",
        ] {
            f.draw_text(&mut s, 16, y, line, ink);
            y += size as i32 + 4;
            if y > h as i32 - 40 { break; }
        }
        y += 6;
    }
    std::fs::write(&out, gfx::png::encode_rgb(w, h, &buf, w)).unwrap();
    println!("wrote {out}");
}
