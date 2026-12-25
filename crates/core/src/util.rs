//! Small helpers: time parsing, Windows-safe file names, hashing.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Stable 64-bit hash for cache keys (FNV-1a; deterministic across runs).
pub fn key_hash(s: &str) -> u64 {
    let mut h = Fnv(0xcbf29ce484222325);
    s.hash(&mut h);
    h.0
}

struct Fnv(u64);
impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= *b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}

pub fn from_unix(secs: i64) -> Option<SystemTime> {
    if secs <= 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse RFC 3339 timestamps such as `2024-05-01T12:34:56Z` or
/// `2024-05-01T12:34:56.123+02:00`.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)? as u32, num(8..10)? as u32);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut idx = 19;
    let mut nanos = 0u32;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let frac = &s[start..idx];
        let digits: String = frac.chars().chain(std::iter::repeat('0')).take(9).collect();
        nanos = digits.parse().unwrap_or(0);
    }
    let offset_secs: i64 = match b.get(idx) {
        Some(b'Z') | Some(b'z') | None => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(idx + 1..idx + 3)?;
            let om = num(idx + 4..idx + 6)?;
            let o = oh * 3600 + om * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => 0,
    };
    let secs = days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - offset_secs;
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::new(secs as u64, nanos))
}

/// MS-DOS date/time (as used by ZIP and RAR4) to SystemTime (treated as UTC).
pub fn from_dos(dos: u32) -> Option<SystemTime> {
    let time = dos & 0xffff;
    let date = dos >> 16;
    let y = 1980 + ((date >> 9) & 0x7f) as i64;
    let m = (date >> 5) & 0x0f;
    let d = date & 0x1f;
    if !(1..=12).contains(&m) || d == 0 {
        return None;
    }
    let hh = ((time >> 11) & 0x1f) as i64;
    let mm = ((time >> 5) & 0x3f) as i64;
    let ss = ((time & 0x1f) * 2) as i64;
    let secs = days_from_civil(y, m, d) * 86400 + hh * 3600 + mm * 60 + ss;
    from_unix(secs)
}

/// Convert to a Windows FILETIME (100ns ticks since 1601-01-01).
pub fn to_filetime(t: Option<SystemTime>) -> u64 {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    match t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        Some(d) => EPOCH_DIFF + d.as_secs() * 10_000_000 + (d.subsec_nanos() / 100) as u64,
        None => EPOCH_DIFF,
    }
}

/// Make a single path component legal on Windows.
pub fn sanitize_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        out.push('_');
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        out.insert(0, '_');
    }
    out
}

/// Assign unique (case-insensitive) names: `a.txt`, `a (2).txt`, ...
pub struct NameDeduper {
    seen: HashSet<String>,
}

impl NameDeduper {
    pub fn new() -> Self {
        Self {
            seen: HashSet::new(),
        }
    }
    pub fn unique(&mut self, name: &str) -> String {
        let name = sanitize_name(name);
        if self.seen.insert(name.to_lowercase()) {
            return name;
        }
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name.as_str(), ""),
        };
        for n in 2.. {
            let cand = format!("{stem} ({n}){ext}");
            if self.seen.insert(cand.to_lowercase()) {
                return cand;
            }
        }
        unreachable!()
    }
}

impl Default for NameDeduper {
    fn default() -> Self {
        Self::new()
    }
}

pub fn ext_lower(name: &str) -> String {
    match name.rfind('.') {
        Some(i) => name[i + 1..].to_ascii_lowercase(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        let t = parse_rfc3339("2024-05-01T12:00:00Z").unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 1714564800);
        let t2 = parse_rfc3339("2024-05-01T14:00:00.500+02:00").unwrap();
        assert_eq!(
            t2.duration_since(UNIX_EPOCH).unwrap().as_millis(),
            1714564800500
        );
    }

    #[test]
    fn names() {
        assert_eq!(sanitize_name("a:b?.txt "), "a_b_.txt");
        assert_eq!(sanitize_name("con.txt"), "_con.txt");
        let mut d = NameDeduper::new();
        assert_eq!(d.unique("A.txt"), "A.txt");
        assert_eq!(d.unique("a.txt"), "a (2).txt");
    }
}
