//! Import heuristics v2: a more forgiving local parser, still without a
//! model. It reads receipts in common European till and e-mail formats
//! (DD/MM/YYYY, DD.MM.YYYY, "14 Jul 26", RFC 2822 dates; "TOTAL EUR 12,40",
//! "Summe", "A PAGAR", "Amount charged"), spots bank statements inside PDFs,
//! and records a content digest so duplicates can be found.
//! It cannot read text inside images: that is where a model is needed.

use crate::classify::{ext, field, is_iso_date};
use crate::{FileInfo, Props, digest, set_prop};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const TOTAL_WORDS: [&str; 7] = ["total", "summe", "a pagar", "amount charged", "amount", "importe", "montant"];

pub struct Receipt {
    pub date: String,
    pub amount: String,
    pub currency: Option<&'static str>,
    pub merchant: Option<String>,
}

fn digits(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(u8::is_ascii_digit)
}

fn num(s: &[u8]) -> u32 {
    s.iter().fold(0, |n, d| n * 10 + (d - b'0') as u32)
}

fn ymd(y: u32, m: u32, d: u32) -> Option<String> {
    ((1..=12).contains(&m) && (1..=31).contains(&d) && (1990..=2100).contains(&y)).then(|| format!("{y:04}-{m:02}-{d:02}"))
}

/// The first date in a line, in any of the supported formats.
pub fn find_date(line: &str) -> Option<String> {
    let b = line.as_bytes();
    for i in 0..b.len() {
        let rest = &b[i..];
        if (i > 0 && b[i - 1].is_ascii_digit()) || !line.is_char_boundary(i) {
            continue;
        }
        // ISO 2026-07-14
        if rest.len() >= 10 && is_iso_date(&line[i..]) {
            return ymd(num(&rest[..4]), num(&rest[5..7]), num(&rest[8..10]));
        }
        // 14/07/2026 or 14.07.2026 (day first)
        if rest.len() >= 10 && digits(&rest[..2]) && matches!(rest[2], b'/' | b'.') && digits(&rest[3..5]) && rest[5] == rest[2] && digits(&rest[6..10]) {
            return ymd(num(&rest[6..10]), num(&rest[3..5]), num(&rest[..2]));
        }
    }
    // "14 Jul 26", "Tue, 14 Jul 2026"
    let words: Vec<&str> = line.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).collect();
    for w in words.windows(3) {
        let Some(m) = MONTHS.iter().position(|m| w[1].get(..3).is_some_and(|p| p.eq_ignore_ascii_case(m))) else { continue };
        let (d, y) = (w[0].as_bytes(), w[2].as_bytes());
        if digits(d) && d.len() <= 2 && digits(y) && (y.len() == 2 || y.len() == 4) {
            let year = if y.len() == 2 { 2000 + num(y) } else { num(y) };
            return ymd(year, m as u32 + 1, num(d));
        }
    }
    None
}

/// The last money amount in a line ("12,40", "€45.00", "3.80 EUR") as "12.40".
pub fn find_amount(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut found = None;
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit()) {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i + 2 < b.len() && matches!(b[i], b',' | b'.') && digits(&b[i + 1..(i + 3).min(b.len())]) && (i + 3 >= b.len() || !b[i + 3].is_ascii_digit())
            {
                found = Some(format!("{}.{}", &line[start..i], &line[i + 1..i + 3]));
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    found
}

fn title_case(s: &str) -> String {
    let all_upper = s.chars().filter(|c| c.is_alphabetic()).all(char::is_uppercase);
    let all_lower = s.chars().filter(|c| c.is_alphabetic()).all(char::is_lowercase);
    if !all_upper && !all_lower {
        return s.to_string();
    }
    s.split(' ')
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(f) => f.to_uppercase().chain(cs.flat_map(char::to_lowercase)).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// Reads a receipt out of free-form text, if it looks like one.
pub fn parse_receipt(text: &str) -> Option<Receipt> {
    let mut date = None;
    let mut amount = None;
    for line in text.lines() {
        let lower = line.to_lowercase();
        if date.is_none() {
            date = find_date(line);
        }
        if TOTAL_WORDS.iter().any(|w| lower.contains(w)) {
            if let Some(a) = find_amount(line) {
                amount = Some(a);
            }
        }
    }
    let (date, amount) = (date?, amount?);
    let currency = (text.contains("EUR") || text.contains('€')).then_some("EUR");
    let merchant = field(text, "merchant")
        .map(String::from)
        .or_else(|| field(text, "subject").and_then(|s| s.split(" from ").nth(1)).map(|s| s.trim().to_string()))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()).map(title_case));
    Some(Receipt { date, amount, currency, merchant })
}

/// "YYYY-MM" of a bank statement, found in the PDF's text.
fn statement_month(content: &[u8]) -> Option<String> {
    let text = core::str::from_utf8(&content[..content.len().min(4096)]).ok()?;
    let lower = text.to_lowercase();
    let at = lower.find("statement")?;
    let b = text.as_bytes();
    (at..b.len().saturating_sub(7)).find_map(|i| {
        (digits(&b[i..i + 4]) && b[i + 4] == b'-' && digits(&b[i + 5..i + 7])).then(|| text[i..i + 7].to_string())
    })
}

/// v1 typing, then everything v2 can add.
pub fn classify(e: &FileInfo, content: &[u8]) -> (&'static str, Props) {
    let (mut ty, mut props) = crate::classify::classify(e, content);
    set_prop(&mut props, "digest", &digest(content));
    let text = core::str::from_utf8(content).ok();
    if matches!(ty, "document" | "note") {
        if let Some(r) = text.and_then(parse_receipt) {
            ty = "receipt";
            set_prop(&mut props, "date", &r.date);
            set_prop(&mut props, "amount", &r.amount);
            if let Some(c) = r.currency {
                set_prop(&mut props, "currency", c);
            }
            if let Some(m) = r.merchant {
                set_prop(&mut props, "merchant", &m);
            }
        }
    }
    if ext(e.name) == "pdf" {
        if let Some(month) = statement_month(content) {
            ty = "statement";
            set_prop(&mut props, "month", &month);
        }
    }
    (ty, props)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_in_many_formats() {
        assert_eq!(find_date("14/07/2026  10:42").as_deref(), Some("2026-07-14"));
        assert_eq!(find_date("Datum 03.10.2025 12:00").as_deref(), Some("2025-10-03"));
        assert_eq!(find_date("14 Jul 26 10h42").as_deref(), Some("2026-07-14"));
        assert_eq!(find_date("Date: Tue, 14 Jul 2026 09:12:00 +0000").as_deref(), Some("2026-07-14"));
        assert_eq!(find_date("Date: 2026-07-14").as_deref(), Some("2026-07-14"));
        assert_eq!(find_date("Order #70012"), None);
        assert_eq!(find_date("Hütte Alpenrose 14.02.2026").as_deref(), Some("2026-02-14"));
        assert_eq!(find_date("hütte alpenrose"), None);
        assert_eq!(find_date("3 Ánimo 26"), None);
    }

    #[test]
    fn amounts() {
        assert_eq!(find_amount("TOTAL EUR        12,40").as_deref(), Some("12.40"));
        assert_eq!(find_amount("Amount charged: €45.00").as_deref(), Some("45.00"));
        assert_eq!(find_amount("Summe 3,80 €").as_deref(), Some("3.80"));
        assert_eq!(find_amount("Order 123"), None);
    }

    #[test]
    fn receipts_in_three_styles() {
        let r = parse_receipt("PASTELARIA BELÉM\nStore 4 · Till 2\n14/07/2026  10:42\n1x Item   3,80\nTOTAL EUR  3,80\nObrigado!\n").unwrap();
        assert_eq!((r.date.as_str(), r.amount.as_str(), r.merchant.as_deref()), ("2026-07-14", "3.80", Some("Pastelaria Belém")));
        let r = parse_receipt("From: billing@bikerental.example\nSubject: Your receipt from Bike Rental\nDate: Tue, 14 Jul 2026 09:12:00 +0000\n\nAmount charged: €45.00\n").unwrap();
        assert_eq!((r.date.as_str(), r.amount.as_str(), r.merchant.as_deref()), ("2026-07-14", "45.00", Some("Bike Rental")));
        assert!(parse_receipt("# Garden 3\n\nPlanted garlic.\n").is_none());
    }
}
