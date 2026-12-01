//! A deterministic 500-file test corpus standing in for a USB stick:
//! receipts, notes, photos (real PNGs), documents and PDFs.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MERCHANTS: [&str; 12] = [
    "Café Lisboa", "Mercado Central", "Pharmacy Rossio", "Bookshop Bertrand", "Taxi Lisboa", "Hotel Alfama",
    "Pastelaria Belém", "Supermarket Pingo", "Train CP Sintra", "Museum Gulbenkian", "Bike Rental", "Bakery Prado",
];
const TRIPS: [(&str, i64); 5] =
    [("Lisbon 2026", 20_648), ("Alps winter", 20_480), ("Berlin", 20_560), ("Beach weekend", 20_620), ("Home", 20_300)];
const TOPICS: [&str; 8] = ["Ideas", "Meeting", "Recipe", "Reading", "Garden", "Budget", "Workout", "Trip plan"];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Days since 1970 → (y, m, d).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn write(root: &Path, rel: &str, data: &[u8], days: i64) -> Result<(), String> {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(&path, data).map_err(|e| e.to_string())?;
    let when = UNIX_EPOCH + Duration::from_secs((days * 86_400 + 12 * 3600) as u64);
    let f = fs::File::options().write(true).open(&path).map_err(|e| e.to_string())?;
    f.set_modified(when).map_err(|e| e.to_string())?;
    Ok(())
}

/// Writes the corpus into `root` (idempotent). Returns the number of files.
pub fn build(root: &Path) -> Result<usize, String> {
    let marker = root.with_extension("ready");
    if fs::read(&marker).is_ok_and(|v| v == b"v2") {
        return Ok(500);
    }
    let _ = fs::remove_dir_all(root);
    let mut rng = Rng(0x5EED_A781_0000_0001);
    let mut n = 0;
    // 220 receipts from Jan 2025 to Nov 2026.
    for i in 0..220 {
        let days = 20_089 + (rng.next() % 690) as i64; // 2025-01-01 .. 2026-11-21
        let (y, m, d) = civil(days);
        let merchant = MERCHANTS[(rng.next() % 12) as usize];
        let cents = 150 + rng.next() % 12_000;
        let body = format!(
            "Merchant: {merchant}\nDate: {y:04}-{m:02}-{d:02}\nTotal: {}.{:02} EUR\n\nReceipt no. {:05}\nThank you for your visit.\n",
            cents / 100,
            cents % 100,
            1000 + i
        );
        write(root, &format!("Receipts/{y}/{m:02}/{y}-{m:02}-{d:02} {merchant} {i}.txt"), body.as_bytes(), days)?;
        n += 1;
    }
    // 120 notes.
    for i in 0..120 {
        let topic = TOPICS[i % TOPICS.len()];
        let days = 20_200 + (rng.next() % 500) as i64;
        let body = format!("# {topic} {i}\n\n- point one about {topic}\n- point two\n\nWritten on day {days}.\n");
        write(root, &format!("Notes/{topic} {i}.md"), body.as_bytes(), days)?;
        n += 1;
    }
    // 100 photos: small real PNGs with a colour per trip.
    for i in 0..100 {
        let (trip, base) = TRIPS[i % TRIPS.len()];
        let days = base + (i / TRIPS.len()) as i64 % 9;
        let (w, h) = (48usize, 32usize);
        let hue = (i * 37 % 255) as u32;
        let pixels: Vec<u32> =
            (0..w * h).map(|p| (hue << 16) | (((p % w) * 5) as u32 & 0xFF) << 8 | ((p / w) * 7) as u32 & 0xFF).collect();
        let png = gfx::png::encode_rgb(w, h, &pixels, w);
        write(root, &format!("Photos/{trip}/IMG_{:04}.png", 1000 + i), &png, days)?;
        n += 1;
    }
    // 40 documents.
    for i in 0..40 {
        let days = 20_100 + (rng.next() % 600) as i64;
        let body = format!("Document {i}\n\nA plain text document about subject {}.\n", rng.next() % 1000);
        write(root, &format!("Documents/Document {i}.txt"), body.as_bytes(), days)?;
        n += 1;
    }
    // 20 PDF statements.
    for i in 0..20 {
        let days = 20_120 + 30 * i as i64;
        let (y, m, _) = civil(days);
        let body = format!("%PDF-1.4\n% Atrium test statement {y}-{m:02}\n1 0 obj << /Type /Catalog >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n");
        write(root, &format!("Documents/Statements/Statement {y}-{m:02} no{i:02}.pdf"), body.as_bytes(), days)?;
        n += 1;
    }
    fs::write(&marker, b"v2").map_err(|e| e.to_string())?;
    let _ = SystemTime::now();
    Ok(n)
}
