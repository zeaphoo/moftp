//! FTP directory listing parsers (T2.2).
//!
//! Preference order: `MLSD` → `POSIX LIST` → `DOS LIST` → `EPLF` → fallback.
//! Every parser is total: malformed lines yield `None` (or an `EntryKind::Unknown`
//! fallback entry) instead of panicking.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use moftp_core::path::{basename, join_remote};
use moftp_core::types::{Entry, EntryKind};
use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListFormat {
    Mlsd,
    Posix,
    Dos,
    Eplf,
    Fallback,
}

fn posix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?P<perm>[bcdlps?\-][rwxstST?\-]{9}[+@.]?)\s+(?P<links>\d+)\s+(?:(?P<owner>\S+)\s+(?P<group>\S+)\s+)?(?P<size>\d+)\s+(?:(?P<iso>\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?)|(?P<mon>[A-Za-z]{3}\s+\d{1,2}\s+(?:\d{2}:\d{2}(?::\d{2})?|\d{4})))\s+(?P<name>.+)$",
        )
        .expect("valid POSIX LIST regex")
    })
}

fn dos_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?P<date>\d{2,4}-\d{2}-\d{2})\s+(?P<time>\d{1,2}:\d{2}(?:\s*[AP]M)?)\s+(?P<size><[^>]+>|[\d,]+)\s+(?P<name>.+)$",
        )
        .expect("valid DOS LIST regex")
    })
}

/// Interpret `ftp:timezone` (UTC/GMT, fixed `[+-]HH:MM` or `[+-]HHMM`).
/// IANA zone names are not loaded (no `chrono-tz` dependency); they fall back to UTC.
fn timezone_offset(tz: &str) -> FixedOffset {
    let tz = tz.trim();
    if tz.is_empty() || matches!(tz.to_ascii_uppercase().as_str(), "UTC" | "GMT" | "Z") {
        return FixedOffset::east_opt(0).unwrap();
    }
    let (sign, rest) = if let Some(r) = tz.strip_prefix('+') {
        (1, r)
    } else if let Some(r) = tz.strip_prefix('-') {
        (-1, r)
    } else {
        return FixedOffset::east_opt(0).unwrap();
    };
    let clean = rest.replace(':', "");
    if clean.len() != 4 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return FixedOffset::east_opt(0).unwrap();
    }
    let hours = clean[..2].parse::<i32>().unwrap_or(0);
    let mins = clean[2..].parse::<i32>().unwrap_or(0);
    FixedOffset::east_opt(sign * (hours * 3600 + mins * 60))
        .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

fn naive_to_utc(naive: NaiveDateTime, tz: &str) -> Option<DateTime<Utc>> {
    timezone_offset(tz)
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_mlsd_time(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S%.f")
        .ok()
        .map(|dt| dt.and_utc())
}

fn parse_iso_time(s: &str, tz: &str) -> Option<DateTime<Utc>> {
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s.trim(), fmt) {
            return naive_to_utc(dt, tz);
        }
    }
    None
}

fn month_number(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_month_time(s: &str, tz: &str) -> Option<DateTime<Utc>> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    let month = month_number(parts[0])?;
    let day: u32 = parts[1].parse().ok()?;
    let date = NaiveDate::from_ymd_opt(Utc::now().year(), month, day)?;
    let third = parts[2];
    let (hour, min, sec, year) = if third.contains(':') {
        let mut t = third.split(':');
        let hour: u32 = t.next()?.parse().ok()?;
        let min: u32 = t.next()?.parse().ok()?;
        let sec: u32 = t.next().unwrap_or("0").parse().unwrap_or(0);
        // POSIX listings omit the year for recent files; roll back if the
        // computed timestamp is more than ~6 months in the future.
        let mut year = Utc::now().year();
        if let Some(dt) = date
            .and_hms_opt(hour, min, sec)
            .and_then(|n| naive_to_utc(n, tz))
        {
            if dt > Utc::now() + chrono::Duration::days(185) {
                year -= 1;
            }
        }
        (hour, min, sec, year)
    } else {
        let year: i32 = third.parse().ok()?;
        (0, 0, 0, year)
    };
    let d = NaiveDate::from_ymd_opt(year, month, day)?;
    let n = d.and_hms_opt(hour, min, sec)?;
    naive_to_utc(n, tz)
}

/// Find the fact/name separator (`"; "`, not escaped with a backslash).
fn split_mlsd(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b';' && bytes[i + 1] == b' ' {
            return Some((&line[..=i], &line[i + 2..]));
        }
        i += 1;
    }
    None
}

fn unescape_mlsd_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(next @ (';' | '\\' | ' ')) => out.push(next),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn perms_from_mode(chars: &str) -> Option<u32> {
    let c: Vec<char> = chars.chars().collect();
    if c.len() != 9 {
        return None;
    }
    let mut bits = 0u32;
    let mut special = 0u32;
    for (i, triple) in c.chunks(3).enumerate() {
        let shift = (2 - i) * 3;
        if triple[0] == 'r' {
            bits |= 0o4 << shift;
        }
        if triple[1] == 'w' {
            bits |= 0o2 << shift;
        }
        match triple[2] {
            'x' => bits |= 0o1 << shift,
            's' => {
                bits |= 0o1 << shift;
                special |= match i {
                    0 => 0o4000,
                    1 => 0o2000,
                    _ => 0,
                };
            }
            'S' => {
                special |= match i {
                    0 => 0o4000,
                    1 => 0o2000,
                    _ => 0,
                };
            }
            't' => {
                bits |= 1;
                special |= 0o1000;
            }
            'T' => special |= 0o1000,
            _ => {}
        }
    }
    Some(bits | special)
}

/// Parse an MLSD (or MLST) fact line. Returns `None` for `cdir`/`pdir` or malformed lines.
pub fn parse_mlsd(line: &str, dir: &str) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (facts_str, raw_name) = match split_mlsd(line) {
        Some(v) => v,
        None => ("", line.strip_prefix(' ')?.trim_start()),
    };
    if raw_name.is_empty() {
        return None;
    }
    let mut kind = EntryKind::Unknown;
    let mut size = None;
    let mut modified = None;
    let mut perms = None;
    let mut link_target = None;
    let mut perm_string: Option<&str> = None;

    for fact in facts_str.split(';') {
        let fact = fact.trim();
        if fact.is_empty() {
            continue;
        }
        let Some((key, value)) = fact.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "type" => {
                kind = match value.trim().to_ascii_lowercase().as_str() {
                    "file" => EntryKind::File,
                    "dir" => EntryKind::Dir,
                    "cdir" | "pdir" => return None,
                    other if other.starts_with("os.unix=slink:") => {
                        link_target = Some(value.trim()["os.unix=slink:".len()..].to_string());
                        EntryKind::Link
                    }
                    _ if value.to_ascii_lowercase().contains("slink")
                        || value.to_ascii_lowercase().contains("symlink") =>
                    {
                        EntryKind::Link
                    }
                    _ => EntryKind::Unknown,
                };
            }
            "os.unix" => {
                if let Some(target) = value
                    .trim()
                    .strip_prefix("slink:")
                    .or_else(|| value.trim().strip_prefix("symlink:"))
                {
                    kind = EntryKind::Link;
                    link_target = Some(target.to_string());
                }
            }
            "size" => size = value.trim().parse::<u64>().ok(),
            "modify" | "modif" => modified = parse_mlsd_time(value.trim()),
            "perm" => perm_string = Some(value.trim()),
            "unix.mode" | "mode" => {
                let v = value.trim().trim_start_matches("0o");
                if let Ok(m) = u32::from_str_radix(v, 8) {
                    perms = Some(m);
                } else if let Ok(m) = v.parse::<u32>() {
                    perms = Some(m);
                }
            }
            _ => {}
        }
    }

    if perms.is_none() {
        if let Some(p) = perm_string.and_then(perms_from_mode) {
            let type_bits = match kind {
                EntryKind::Dir => 0o040000,
                EntryKind::Link => 0o120000,
                EntryKind::File => 0o100000,
                EntryKind::Unknown => 0,
            };
            perms = Some(p | type_bits);
        }
    }
    let type_bits = match kind {
        EntryKind::Dir => 0o040000,
        EntryKind::Link => 0o120000,
        EntryKind::File => 0o100000,
        EntryKind::Unknown => 0,
    };
    if let Some(m) = perms {
        if m & 0o170000 == 0 {
            perms = Some(m | type_bits);
        }
    }

    let name = unescape_mlsd_name(raw_name.trim());
    let name = basename(&name);
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut e = Entry::new(name.clone(), join_remote(dir, &name), kind);
    e.size = size;
    e.modified = modified;
    e.perms = perms;
    e.link_target = link_target;
    e.raw = Some(line.to_string());
    Some(e)
}

/// Parse one Unix/POSIX `LIST` line (including `ls -l` symlink `->` notation).
pub fn parse_posix(line: &str, dir: &str, timezone: &str) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let caps = posix_re().captures(line)?;
    let perm = caps.name("perm")?.as_str();
    let (kind, type_bits) = match perm.as_bytes()[0] {
        b'd' => (EntryKind::Dir, 0o040000u32),
        b'l' => (EntryKind::Link, 0o120000),
        b'-' => (EntryKind::File, 0o100000),
        _ => (EntryKind::Unknown, 0),
    };
    // Trailing '+', '.' or '@' (ACL / SELinux / macOS) is ignored.
    let perms = perms_from_mode(&perm[1..10])? | type_bits;
    let size = caps.name("size")?.as_str().parse::<u64>().ok()?;
    let modified = if let Some(iso) = caps.name("iso") {
        parse_iso_time(iso.as_str(), timezone)
    } else if let Some(mon) = caps.name("mon") {
        parse_month_time(mon.as_str(), timezone)
    } else {
        None
    };

    let raw_name = caps.name("name")?.as_str().trim();
    let (name, link_target) = if kind == EntryKind::Link {
        if let Some((n, target)) = raw_name.split_once(" -> ") {
            (n.trim(), Some(target.trim().to_string()))
        } else {
            (raw_name, None)
        }
    } else {
        (raw_name, None)
    };
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut e = Entry::new(name.to_string(), join_remote(dir, name), kind);
    e.size = Some(size);
    e.modified = modified;
    e.perms = Some(perms);
    e.link_target = link_target;
    e.raw = Some(line.to_string());
    Some(e)
}

/// Parse a Windows / IIS-style DOS `LIST` line (`<DIR>` and 12h/24h times).
pub fn parse_dos(line: &str, dir: &str, timezone: &str) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let caps = dos_re().captures(line)?;
    let date = caps.name("date")?.as_str();
    let time = caps.name("time")?.as_str().trim();
    let size_field = caps.name("size")?.as_str();
    let name = caps.name("name")?.as_str().trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }

    let (year, month, day) = {
        let p: Vec<u32> = date
            .split('-')
            .map(|s| s.parse().ok())
            .collect::<Option<_>>()?;
        if p.len() != 3 {
            return None;
        }
        if p[0] > 99 {
            // YYYY-MM-DD
            (p[0] as i32, p[1], p[2])
        } else {
            // MM-DD-YY: two-digit year 70..99 -> 1970..1999, 00..69 -> 2000..2069.
            let y = if p[2] >= 70 {
                1900 + p[2] as i32
            } else {
                2000 + p[2] as i32
            };
            (y, p[0], p[1])
        }
    };
    let (hour, min) = {
        let (t, ampm) = if let Some(rest) = time.strip_suffix("AM") {
            (rest.trim(), Some(false))
        } else if let Some(rest) = time.strip_suffix("PM") {
            (rest.trim(), Some(true))
        } else {
            (time, None)
        };
        let mut parts = t.split(':');
        let mut h: u32 = parts.next()?.parse().ok()?;
        let m: u32 = parts.next()?.parse().ok()?;
        if let Some(pm) = ampm {
            if pm && h < 12 {
                h += 12;
            } else if !pm && h == 12 {
                h = 0;
            }
        }
        (h, m)
    };
    let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, min, 0)?;
    let modified = naive_to_utc(naive, timezone);

    let (kind, size) = match size_field {
        "<DIR>" => (EntryKind::Dir, None),
        "<JUNCTION>" | "<SYMLINK>" => (EntryKind::Link, None),
        s => {
            let n = s.replace(',', "").parse::<u64>().ok()?;
            (EntryKind::File, Some(n))
        }
    };
    let perms = match kind {
        EntryKind::Dir => Some(0o040755),
        EntryKind::Link => Some(0o120777),
        EntryKind::File => Some(0o100644),
        EntryKind::Unknown => None,
    };
    let mut e = Entry::new(name.to_string(), join_remote(dir, name), kind);
    e.size = size;
    e.modified = modified;
    e.perms = perms;
    e.raw = Some(line.to_string());
    Some(e)
}

/// Parse an EPLF listing line (`+i8388621.48594,m825718503,r,s607,u1005,g100,name`).
pub fn parse_eplf(line: &str, dir: &str) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let body = line.strip_prefix('+')?;
    let (is_dir, facts_str) = match body.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let mut parts: Vec<&str> = facts_str.split(',').collect();
    let name = parts.pop()?.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut size = None;
    let mut modified = None;
    let mut is_file = false;
    for fact in parts {
        if let Some(rest) = fact.strip_prefix('s') {
            if let Ok(n) = rest.parse::<u64>() {
                size = Some(n);
            }
        } else if let Some(rest) = fact.strip_prefix('m') {
            if let Ok(secs) = rest.parse::<f64>() {
                let secs_i = secs.floor() as i64;
                let nanos = ((secs - secs.floor()) * 1e9).round().max(0.0) as u32;
                if let Some(dt) = DateTime::<Utc>::from_timestamp(secs_i, nanos) {
                    modified = Some(dt);
                }
            }
        } else if fact == "r" {
            is_file = true;
        }
    }
    let kind = if is_dir {
        EntryKind::Dir
    } else if is_file || size.is_some() {
        EntryKind::File
    } else {
        EntryKind::Unknown
    };
    let perms = match kind {
        EntryKind::Dir => Some(0o040755),
        EntryKind::Link => Some(0o120777),
        EntryKind::File => Some(0o100644),
        EntryKind::Unknown => None,
    };
    let mut e = Entry::new(name.to_string(), join_remote(dir, name), kind);
    e.size = if is_dir { None } else { size };
    e.modified = modified;
    e.perms = perms;
    e.raw = Some(line.to_string());
    Some(e)
}

/// Last-resort parser: extracts whitespace-delimited last token, with `EntryKind::Unknown`.
/// Never panics on arbitrary bytes/server output.
pub fn parse_fallback(line: &str, dir: &str) -> Option<Entry> {
    let trimmed = line.trim_end_matches(['\r', '\n']).trim();
    if trimmed.is_empty() || trimmed.starts_with("total ") || trimmed.contains("Directory of ") {
        return None;
    }
    let name = trimmed.split_whitespace().last()?;
    if name == "." || name == ".." {
        return None;
    }
    let mut e = Entry::new(name.to_string(), join_remote(dir, name), EntryKind::Unknown);
    e.raw = Some(trimmed.to_string());
    Some(e)
}

/// Try parsers in priority order: MLSD, POSIX LIST, DOS LIST, EPLF, fallback.
pub fn parse_line(line: &str, dir: &str, timezone: &str) -> (Option<Entry>, ListFormat) {
    let line = line.trim_end_matches('\r');
    if let Some(e) = parse_mlsd(line, dir) {
        return (Some(e), ListFormat::Mlsd);
    }
    if line.starts_with('+') {
        if let Some(e) = parse_eplf(line, dir) {
            return (Some(e), ListFormat::Eplf);
        }
    }
    if let Some(e) = parse_posix(line, dir, timezone) {
        return (Some(e), ListFormat::Posix);
    }
    if let Some(e) = parse_dos(line, dir, timezone) {
        return (Some(e), ListFormat::Dos);
    }
    if let Some(e) = parse_fallback(line, dir) {
        return (Some(e), ListFormat::Fallback);
    }
    (None, ListFormat::Fallback)
}

/// Parse a full listing into sorted entries, excluding `.` and `..`.
pub fn parse_lines(lines: &[String], dir: &str, timezone: &str) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(lines.len());
    for line in lines {
        if let (Some(entry), _) = parse_line(line, dir, timezone) {
            entries.push(entry);
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Merge POSIX `LIST -l` symlink facts (`name -> target`) into an MLSD listing
/// by name. Only entries with a `->` target are corrected, so ordinary files
/// and directories keep their MLSD metadata unchanged.
pub fn merge_posix_symlinks(
    entries: &mut [Entry],
    posix_lines: &[String],
    dir: &str,
    timezone: &str,
) {
    let links: BTreeMap<String, Entry> = posix_lines
        .iter()
        .filter_map(|line| parse_posix(line, dir, timezone))
        .filter(|e| e.kind == EntryKind::Link && e.link_target.is_some())
        .map(|e| (e.name.clone(), e))
        .collect();
    if links.is_empty() {
        return;
    }
    for entry in entries.iter_mut() {
        if let Some(link) = links.get(entry.name.as_str()) {
            entry.kind = EntryKind::Link;
            entry.link_target = link.link_target.clone();
            entry.size = link.size;
            entry.perms = link.perms;
            entry.modified = link.modified;
            entry.raw = link.raw.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_and_unknown_fallback() {
        let (e, fmt) = parse_line(
            "type=file;size=12;modify=20260101000000;UNIX.mode=0644; README.txt",
            "/root",
            "UTC",
        );
        assert_eq!(fmt, ListFormat::Mlsd);
        let e = e.unwrap();
        assert_eq!(e.size, Some(12));
        assert_eq!(e.perms, Some(0o100644));
        assert_eq!(e.modified.unwrap().timestamp(), 1_767_225_600);

        let (e, fmt) = parse_line("some strange server line", "/root", "UTC");
        assert_eq!(fmt, ListFormat::Fallback);
        assert_eq!(e.unwrap().kind, EntryKind::Unknown);
        assert!(parse_line("", "/root", "UTC").0.is_none());
    }

    #[test]
    fn merge_posix_symlinks_corrects_mlsd_entries_by_name() {
        let mlsd = [
            "type=file;size=12;modify=20260101000000;UNIX.mode=0644; README.txt".to_string(),
            "type=file;size=12;modify=20260101000000;UNIX.mode=0644; link.txt".to_string(),
            "type=dir;modify=20260101000000;UNIX.mode=0755; dir_link".to_string(),
        ];
        let mut entries = parse_lines(&mlsd, "/root", "UTC");
        let posix = [
            "-rw-r--r-- 1 owner group 12 2026-01-01 00:00 README.txt".to_string(),
            "lrwxrwxrwx 1 owner group 10 2026-01-01 00:00 link.txt -> README.txt".to_string(),
            "lrwxrwxrwx 1 owner group 4 2026-01-01 00:00 dir_link -> sub1".to_string(),
        ];
        merge_posix_symlinks(&mut entries, &posix, "/root", "UTC");

        let readme = entries.iter().find(|e| e.name == "README.txt").unwrap();
        assert_eq!(readme.kind, EntryKind::File);
        assert_eq!(readme.size, Some(12));
        assert_eq!(readme.link_target, None);

        let link = entries.iter().find(|e| e.name == "link.txt").unwrap();
        assert_eq!(link.kind, EntryKind::Link);
        assert_eq!(link.link_target.as_deref(), Some("README.txt"));
        assert_eq!(link.size, Some(10));
        assert_eq!(link.perms, Some(0o120777));

        let dir_link = entries.iter().find(|e| e.name == "dir_link").unwrap();
        assert_eq!(dir_link.kind, EntryKind::Link);
        assert_eq!(dir_link.link_target.as_deref(), Some("sub1"));
    }
}
