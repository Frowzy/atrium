//! Weft's one number type: exact fixed-point with six decimals, held in an
//! i64 (about ±9.2 trillion). Money stays right to the cent, and every run
//! gives the same answer on every machine.

use alloc::string::String;

pub const SCALE: i64 = 1_000_000;

pub fn from_int(n: i64) -> Option<i64> {
    n.checked_mul(SCALE)
}

/// "12", "-3.5", "0.000001". More than 6 decimals is refused.
pub fn parse(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() && frac.is_empty() || frac.len() > 6 || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v: i64 = 0;
    for b in int.bytes() {
        v = v.checked_mul(10)?.checked_add((b - b'0') as i64)?;
    }
    v = v.checked_mul(SCALE)?;
    let mut f: i64 = 0;
    for (k, b) in frac.bytes().enumerate() {
        f += (b - b'0') as i64 * 10i64.pow(5 - k as u32);
    }
    v = v.checked_add(f)?;
    Some(if neg { -v } else { v })
}

/// Parses text that people write as numbers: also "1 234,50", "€12.30", "12,5".
pub fn parse_loose(s: &str) -> Option<i64> {
    let t: String = s.trim().chars().filter(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-')).collect();
    if t.is_empty() {
        return None;
    }
    // A comma followed by 1-2 digits at the end is a decimal comma.
    let t = match t.rfind(',') {
        Some(k) if t.len() - k <= 3 && !t[k..].contains('.') => {
            let (a, b) = t.split_at(k);
            alloc::format!("{}.{}", a.replace(['.', ','], ""), &b[1..])
        }
        _ => t.replace(',', ""),
    };
    parse(&t)
}

/// The shortest exact form: "12", "12.5", "0.000001", "-3".
pub fn format(v: i64) -> String {
    let neg = v < 0;
    let a = v.unsigned_abs();
    let (int, frac) = (a / SCALE as u64, a % SCALE as u64);
    let mut s = if neg { String::from("-") } else { String::new() };
    s += &alloc::format!("{int}");
    if frac != 0 {
        let f = alloc::format!("{frac:06}");
        s.push('.');
        s += f.trim_end_matches('0');
    }
    s
}

pub fn mul(a: i64, b: i64) -> Option<i64> {
    let p = (a as i128) * (b as i128);
    // Round half away from zero.
    let q = (p + if p >= 0 { SCALE as i128 / 2 } else { -(SCALE as i128 / 2) }) / SCALE as i128;
    i64::try_from(q).ok()
}

pub fn div(a: i64, b: i64) -> Option<i64> {
    if b == 0 {
        return None;
    }
    let (n, d) = ((a as i128) * (SCALE as i128), b as i128);
    let (mut q, r) = (n / d, n % d);
    // Round half away from zero.
    if 2 * r.abs() >= d.abs() {
        q += if (n < 0) == (d < 0) { 1 } else { -1 };
    }
    i64::try_from(q).ok()
}

/// Rounds to `places` decimals (0-6), half away from zero.
pub fn round(v: i64, places: u32) -> i64 {
    let unit = 10i64.pow(6 - places.min(6));
    let r = v.unsigned_abs() as i64 % unit;
    let down = v.abs() - r;
    let m = if r * 2 >= unit { down + unit } else { down };
    if v < 0 { -m } else { m }
}
