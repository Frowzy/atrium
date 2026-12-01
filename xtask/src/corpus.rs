//! A deterministic 500-file test corpus standing in for a USB stick, made
//! deliberately messy, with a ground-truth manifest for the benchmark.
//!
//! Version 3 replaces the tidy v2 corpus (every receipt had `Merchant:/Date:/
//! Total:` lines in a dated folder, so any heuristic scored perfectly). Now:
//! - 220 receipts: 120 tidy, 40 till scans in local formats (DD/MM/YYYY,
//!   "TOTAL EUR 12,40", "Summe", "A PAGAR"), 25 e-mailed receipts in Downloads,
//!   20 photographed receipts (text rendered into PNGs in DCIM), and 15
//!   duplicate downloads of tidy receipts;
//! - 120 notes: 90 titled, 20 "Untitled", 10 loose .txt files on the Desktop;
//! - 100 photos: 60 in trip folders, 40 unsorted in DCIM;
//! - 40 documents and 20 bank statements (8 of them as "statement(3).pdf").
//!
//! `<root>.truth.tsv` records what each file really is: kind, date, merchant,
//! amount, trip, topic and duplicate-of. It is the benchmark's answer key.

use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

pub const VERSION: &[u8] = b"v3.1";

const HOME: [&str; 8] = [
    "Greenleaf Market", "City Pharmacy", "Corner Bakery", "Northside Books", "Metro Taxi", "Fuel Stop", "Hardware Depot",
    "Cinema Royal",
];
const ONLINE: [&str; 5] = ["Bike Rental", "Streamflix", "Booking Hotels", "Airline TAP", "Northside Books Online"];

pub struct Trip {
    pub name: &'static str,
    pub start: (i64, u32, u32),
    pub days: i64,
    merchants: &'static [&'static str],
}

pub const TRIPS: [Trip; 4] = [
    Trip {
        name: "Lisbon",
        start: (2026, 7, 10),
        days: 10,
        merchants: &["Café Lisboa", "Pastelaria Belém", "Hotel Alfama", "Taxi Lisboa", "Train CP Sintra", "Museum Gulbenkian"],
    },
    Trip { name: "Alps", start: (2026, 2, 14), days: 8, merchants: &["Skischule Arlberg", "Hütte Alpenrose", "Sport Rental Lech"] },
    Trip { name: "Berlin", start: (2025, 10, 3), days: 5, merchants: &["Späti Kreuzberg", "BVG Ticket", "Museumsinsel Berlin"] },
    Trip { name: "Beach weekend", start: (2026, 8, 22), days: 3, merchants: &["Beach Bar Sol", "Surf Rental"] },
];

const TOPICS: [&str; 8] = ["Ideas", "Meeting", "Recipe", "Reading", "Garden", "Budget", "Workout", "Trip plan"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len() as u64) as usize]
    }
}

/// Days since 1970 → (y, m, d).
pub fn civil(days: i64) -> (i64, u32, u32) {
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

/// (y, m, d) → days since 1970.
pub fn days_from_civil((y, m, d): (i64, u32, u32)) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn iso(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn trip_on(days: i64) -> Option<&'static Trip> {
    TRIPS.iter().find(|t| {
        let s = days_from_civil(t.start);
        days >= s && days < s + t.days
    })
}

/// One file's ground truth.
#[derive(Default, Clone)]
pub struct Truth {
    pub path: String,
    pub kind: &'static str,
    pub date: String,
    pub merchant: String,
    pub amount: String,
    pub trip: String,
    pub topic: String,
    pub dup_of: String,
    pub format: &'static str,
}

struct Writer<'a> {
    root: &'a Path,
    truth: Vec<Truth>,
}

impl Writer<'_> {
    fn put(&mut self, t: Truth, data: &[u8], days: i64) -> Result<(), String> {
        let path = self.root.join(&t.path);
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::write(&path, data).map_err(|e| e.to_string())?;
        let when = UNIX_EPOCH + Duration::from_secs((days * 86_400 + 12 * 3600) as u64);
        let f = fs::File::options().write(true).open(&path).map_err(|e| e.to_string())?;
        f.set_modified(when).map_err(|e| e.to_string())?;
        self.truth.push(t);
        Ok(())
    }
}

fn euros(cents: u64, sep: char) -> String {
    format!("{}{sep}{:02}", cents / 100, cents % 100)
}

/// A till receipt as it comes out of a scanner's OCR, in one of three local styles.
fn scan_text(rng: &mut Rng, merchant: &str, days: i64, cents: u64) -> String {
    let (y, m, d) = civil(days);
    let (h, min) = (8 + rng.below(12), rng.below(60));
    let items = ["Item", "Artigo", "Ware"];
    let mut lines = Vec::new();
    match rng.below(3) {
        0 => {
            lines.push(merchant.to_uppercase());
            lines.push(format!("Store {} · Till {}", 1 + rng.below(200), 1 + rng.below(6)));
            lines.push(format!("{d:02}/{m:02}/{y}  {h:02}:{min:02}"));
            lines.push(format!("1x {}        {}", items[0], euros(cents, ',')));
            lines.push(format!("TOTAL EUR        {}", euros(cents, ',')));
            lines.push("Obrigado!".into());
        }
        1 => {
            lines.push(merchant.into());
            lines.push(format!("Datum {d:02}.{m:02}.{y} {h:02}:{min:02}"));
            lines.push(format!("{}  {}", items[2], euros(cents, ',')));
            lines.push(format!("Summe {} €", euros(cents, ',')));
            lines.push("Vielen Dank".into());
        }
        _ => {
            lines.push(merchant.to_lowercase());
            lines.push(format!("{d} {} {:02} {h:02}h{min:02}", MONTHS[m as usize - 1], y % 100));
            lines.push(format!("{} .......... {}", items[1], euros(cents, ',')));
            lines.push(format!("A PAGAR {}", euros(cents, ',')));
        }
    }
    lines.join("\n") + "\n"
}

/// A photographed receipt: the text rendered into a PNG.
fn receipt_png(text: &str) -> Vec<u8> {
    use gfx::font::{Font, Weight};
    let (w, h) = (300usize, 200usize);
    let mut buf = vec![0u32; w * h];
    let mut s = gfx::Surface::new(&mut buf, w, h, w);
    s.fill(gfx::Rgb(0xEDE8DC));
    s.fill_rect(gfx::Rect::new(20, 8, 260, 184), gfx::Rgb(0xFBFAF5));
    let mut font = Font::new(16, Weight::Regular);
    let mut y = 18;
    for line in text.lines() {
        font.draw_text(&mut s, 30, y, line, gfx::Rgb(0x333333));
        y += 22;
    }
    gfx::png::encode_rgb(w, h, &buf, w)
}

fn note_body(rng: &mut Rng, topic: &str, days: i64) -> String {
    let date = iso(days);
    match topic {
        "Garden" => format!(
            "Planted {} along the south fence. Water every {} days; the {} need netting.\n",
            rng.pick(&["tomatoes and basil", "garlic", "runner beans", "lettuce"]),
            2 + rng.below(3),
            rng.pick(&["strawberries", "blueberries"])
        ),
        "Workout" => {
            let mut s = String::from("Workout log\n");
            for k in 0..3 {
                s += &format!("{} {} {} km\n", iso(days - k * 2), rng.pick(&["run", "cycle", "swim"]), 3 + rng.below(8));
            }
            s
        }
        "Recipe" => format!(
            "{} for {} people. Ingredients: {}.\n",
            rng.pick(&["Bacalhau à Brás", "Lentil soup", "Pastéis de nata", "Risotto"]),
            2 + rng.below(4),
            rng.pick(&["eggs, potatoes, onion", "lentils, carrots, cumin", "flour, butter, cream"])
        ),
        "Budget" => format!("Monthly budget check on {date}: groceries {} EUR, transport {} EUR.\n", 200 + rng.below(200), 40 + rng.below(80)),
        "Trip plan" => {
            let t = &TRIPS[rng.below(TRIPS.len() as u64) as usize];
            format!("Plan for {}: arrive {}, {} nights. Book {}.\n", t.name, iso(days_from_civil(t.start)), t.days - 1, t.merchants[0])
        }
        "Meeting" => format!("Meeting with {} about {}. Action: send notes by Friday.\n", rng.pick(&["Sam", "Ana", "Jo"]), rng.pick(&["the lease", "Q3 taxes", "the garden"])),
        "Reading" => format!("Reading {}: {}.\n", rng.pick(&["The Overstory", "Middlemarch", "Gödel, Escher, Bach"]), rng.pick(&["slow start", "loved chapter 3"])),
        _ => format!("Idea: {}.\n", rng.pick(&["a shared shopping list", "fix the bike lights", "photo book of Lisbon"])),
    }
}

/// Writes the corpus into `root` (idempotent) and its answer key next to it.
/// Returns the number of files.
pub fn build(root: &Path) -> Result<usize, String> {
    let marker = root.with_extension("ready");
    if fs::read(&marker).is_ok_and(|v| v == VERSION) {
        return Ok(500);
    }
    let _ = fs::remove_dir_all(root);
    let mut rng = Rng(0x5EED_A781_0000_0003);
    let mut w = Writer { root, truth: Vec::new() };
    let (first, last) = (days_from_civil((2025, 1, 1)), days_from_civil((2026, 11, 21)));

    // 205 distinct receipts in four formats, then 15 duplicate downloads.
    let mut formats: Vec<&'static str> =
        [("tidy", 120), ("scan", 40), ("email", 25), ("photo", 20)].iter().flat_map(|(f, n)| std::iter::repeat_n(*f, *n)).collect();
    for i in (1..formats.len()).rev() {
        formats.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut tidy = Vec::new();
    for (i, fmt) in formats.into_iter().enumerate() {
        let (merchant, days) = if fmt == "email" {
            (rng.pick(&ONLINE).to_string(), first + rng.below((last - first) as u64) as i64)
        } else if rng.below(10) < 3 {
            let t = &TRIPS[rng.below(TRIPS.len() as u64) as usize];
            (rng.pick(t.merchants).to_string(), days_from_civil(t.start) + rng.below(t.days as u64) as i64)
        } else {
            (rng.pick(&HOME).to_string(), first + rng.below((last - first) as u64) as i64)
        };
        let cents = 150 + rng.below(12_000);
        let (y, m, d) = civil(days);
        let trip = trip_on(days).filter(|t| t.merchants.contains(&merchant.as_str())).map_or("", |t| t.name);
        let mut t = Truth {
            kind: "receipt",
            date: iso(days),
            merchant: merchant.clone(),
            amount: euros(cents, '.'),
            trip: trip.into(),
            format: fmt,
            ..Default::default()
        };
        let data = match fmt {
            "tidy" => {
                t.path = format!("Receipts/{y}/{m:02}/{y}-{m:02}-{d:02} {merchant} {i}.txt");
                tidy.push((t.clone(), days));
                format!(
                    "Merchant: {merchant}\nDate: {y:04}-{m:02}-{d:02}\nTotal: {} EUR\n\nReceipt no. {:05}\nThank you for your visit.\n",
                    euros(cents, '.'),
                    1000 + i
                )
                .into_bytes()
            }
            "scan" => {
                t.path = format!("Receipts/{y}/{m:02}/scan_{:04}.txt", 100 + i);
                scan_text(&mut rng, &merchant, days, cents).into_bytes()
            }
            "email" => {
                t.path = format!("Downloads/Your receipt from {merchant} ({i}).txt");
                let slug: String = merchant.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
                format!(
                    "From: billing@{slug}.example\nSubject: Your receipt from {merchant}\nDate: {}, {d} {} {y} 09:12:00 +0000\n\n\
                     Thanks for your order.\nAmount charged: €{}\nOrder #{}\n",
                    WEEKDAYS[(days + 4).rem_euclid(7) as usize],
                    MONTHS[m as usize - 1],
                    euros(cents, '.'),
                    70_000 + i
                )
                .into_bytes()
            }
            _ => {
                t.path = format!("DCIM/IMG_{}.png", 4000 + i);
                receipt_png(&scan_text(&mut rng, &merchant, days, cents))
            }
        };
        w.put(t, &data, days)?;
    }
    for k in 0..15 {
        let (orig, days) = tidy[(k * 7) % tidy.len()].clone();
        let name = orig.path.rsplit('/').next().unwrap().trim_end_matches(".txt").to_string();
        let data = fs::read(root.join(&orig.path)).map_err(|e| e.to_string())?;
        let t = Truth { path: format!("Downloads/{name} (1).txt"), dup_of: orig.path.clone(), format: "duplicate", ..orig };
        w.put(t, &data, days + 1)?;
    }

    // 120 notes.
    let loose = ["todo", "garden ideas", "packing list", "gift ideas", "books to read", "workout plan", "meeting notes", "recipes to try", "budget 2026", "trip ideas"];
    let loose_topic = ["Ideas", "Garden", "Trip plan", "Ideas", "Reading", "Workout", "Meeting", "Recipe", "Budget", "Trip plan"];
    for i in 0..120 {
        let days = days_from_civil((2025, 6, 1)) + rng.below(540) as i64;
        let (topic, path, body) = if i < 90 {
            let topic = TOPICS[i % TOPICS.len()];
            (topic, format!("Notes/{topic} {i}.md"), format!("# {topic} {i}\n\n{}", note_body(&mut rng, topic, days)))
        } else if i < 110 {
            let topic = TOPICS[rng.below(TOPICS.len() as u64) as usize];
            (topic, format!("Notes/Untitled {}.md", i - 89), note_body(&mut rng, topic, days))
        } else {
            let k = i - 110;
            (loose_topic[k], format!("Desktop/{}.txt", loose[k]), note_body(&mut rng, loose_topic[k], days))
        };
        let t = Truth { path, kind: "note", date: iso(days), topic: topic.into(), format: if i < 90 { "titled" } else { "loose" }, ..Default::default() };
        w.put(t, body.as_bytes(), days)?;
    }

    // 100 photos: 60 sorted into trip folders, 40 unsorted in DCIM.
    for i in 0..100 {
        let days = if i % 5 == 4 {
            first + rng.below((last - first) as u64) as i64
        } else {
            let t = &TRIPS[i % 4];
            days_from_civil(t.start) + rng.below(t.days as u64) as i64
        };
        let trip = trip_on(days).map_or("", |t| t.name);
        let path = if i < 60 && !trip.is_empty() {
            format!("Photos/{trip}/IMG_{:04}.png", 1000 + i)
        } else {
            format!("DCIM/IMG_{:04}.png", 1000 + i)
        };
        let (pw, ph) = (48usize, 32usize);
        let hue = (i * 37 % 255) as u32;
        let pixels: Vec<u32> =
            (0..pw * ph).map(|p| (hue << 16) | (((p % pw) * 5) as u32 & 0xFF) << 8 | ((p / pw) * 7) as u32 & 0xFF).collect();
        let t = Truth { path, kind: "photo", date: iso(days), trip: trip.into(), format: "photo", ..Default::default() };
        w.put(t, &gfx::png::encode_rgb(pw, ph, &pixels, pw), days)?;
    }

    // 40 documents.
    let titles = ["Lease agreement", "Car insurance policy", "CV", "Tax return notes", "Warranty", "Pension letter", "Gym contract", "Vet record"];
    for i in 0..40 {
        let days = first + rng.below((last - first) as u64) as i64;
        let title = titles[i % titles.len()];
        let body = format!("{title}\n\nReference {}-{}.\nKeep until {}.\n", title.len(), 100 + i, civil(days).0 + 7);
        let t = Truth { path: format!("Documents/{title} {}.txt", i / titles.len() + 1), kind: "document", date: iso(days), topic: title.into(), format: "document", ..Default::default() };
        w.put(t, body.as_bytes(), days)?;
    }

    // 20 monthly bank statements, 8 of them as anonymous downloads.
    for i in 0..20 {
        let (y, m) = (2025 + (2 + i as i64) / 12, ((2 + i) % 12 + 1) as u32);
        let days = days_from_civil((y, m, 1)) + 25;
        let path = if i % 5 < 3 {
            format!("Documents/Statements/Statement {y}-{m:02}.pdf")
        } else {
            format!("Downloads/statement({i}).pdf")
        };
        let body = format!("%PDF-1.4\n% Bank statement {y}-{m:02}, account ending 4471\n1 0 obj << /Type /Catalog >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n");
        let t = Truth { path, kind: "statement", date: format!("{y:04}-{m:02}"), format: "pdf", ..Default::default() };
        w.put(t, body.as_bytes(), days)?;
    }

    let n = w.truth.len();
    let mut tsv = String::from("path\tkind\tdate\tmerchant\tamount\ttrip\ttopic\tdup_of\tformat\n");
    for t in &w.truth {
        tsv += &format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", t.path, t.kind, t.date, t.merchant, t.amount, t.trip, t.topic, t.dup_of, t.format);
    }
    fs::write(root.with_extension("truth.tsv"), tsv).map_err(|e| e.to_string())?;
    fs::write(&marker, VERSION).map_err(|e| e.to_string())?;
    Ok(n)
}
