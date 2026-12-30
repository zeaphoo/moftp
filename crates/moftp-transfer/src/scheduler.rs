//! Delayed and periodic jobs: `at` / `repeat` (WBS T7.4; SPEC §6.3).
//!
//! Both produce ordinary [`JobManager`] jobs, so they appear in `jobs` and are
//! cancelled by `kill <id>` or `kill all`. Waiting happens via cancellable
//! `tokio::time::sleep` outside the `net:connection-limit` semaphore.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveTime, TimeZone};
use moftp_core::error::{Error, Result};

use crate::jobs::{JobExec, JobExecWithProgress, JobManager};

/// Parse an `at` time specification into a delay from `now` (B5.1).
///
/// Supported forms:
/// - `HH:MM` / `HH:MM:SS`, optionally suffixed with `today` / `tomorrow`
///   (a clock time at or before `now` is interpreted as tomorrow),
/// - `now+Ns` / `now-Ns` / `+Ns` / `-Ns` with `s`/`m`/`h`/`d` units and
///   compound offsets such as `now+1h30m` (past offsets execute immediately),
/// - `now`, `today`, `yesterday`, `week ago` (and `N days ago`, etc.),
///   `tomorrow`,
/// - an existing local file path (its mtime is used as the target time).
pub fn parse_time_spec(spec: &str) -> Result<Duration> {
    parse_time_spec_at(spec, Local::now())
}

/// Variant of [`parse_time_spec`] taking an explicit local timestamp for tests.
/// The local-file mtime fallback is only consulted after all time grammars fail.
pub fn parse_time_spec_at(spec: &str, now: DateTime<Local>) -> Result<Duration> {
    let invalid = || Error::Command(format!("invalid at time specification: {spec}"));
    let raw = spec.trim();
    if raw.is_empty() {
        return Err(invalid());
    }
    let compact: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    match compact.as_str() {
        "now" | "today" | "yesterday" | "weekago" | "1weekago" => {
            return Ok(Duration::ZERO);
        }
        "tomorrow" => return Ok(Duration::from_secs(86_400)),
        _ => {}
    }
    if let Some(offset) = compact
        .strip_prefix("now+")
        .or_else(|| compact.strip_prefix('+'))
    {
        return parse_offset(offset)
            .map(Duration::from_secs)
            .ok_or_else(invalid);
    }
    if let Some(offset) = compact
        .strip_prefix("now-")
        .or_else(|| compact.strip_prefix('-'))
    {
        return parse_offset(offset)
            .map(|_| Duration::ZERO)
            .ok_or_else(invalid);
    }
    if let Some(ago) = compact.strip_suffix("ago") {
        if parse_ago(ago).is_some() {
            return Ok(Duration::ZERO);
        }
    }
    let (clock, day_word) = split_clock_and_day(&compact);
    if let Some((h, m, s)) = parse_clock(clock) {
        let date = if day_word == Some("tomorrow") {
            now.date_naive().succ_opt().ok_or_else(invalid)?
        } else {
            now.date_naive()
        };
        let local = now
            .timezone()
            .from_local_datetime(&date.and_time(NaiveTime::from_hms_opt(h, m, s).unwrap()))
            .single()
            .ok_or_else(invalid)?;
        let target = if local <= now && day_word != Some("tomorrow") {
            local
                .checked_add_signed(ChronoDuration::days(1))
                .ok_or_else(invalid)?
        } else {
            local
        };
        return target
            .signed_duration_since(now)
            .to_std()
            .map_err(|_| invalid());
    }
    // Optional lftp-style file mtime reference: `at <file> -- <cmd>`.
    let path = moftp_core::path::expand_tilde(raw);
    if let Ok(meta) = std::fs::metadata(&path) {
        if let Ok(mtime) = meta.modified() {
            let target: DateTime<Local> = DateTime::from(mtime);
            return Ok(target
                .signed_duration_since(now)
                .to_std()
                .unwrap_or(Duration::ZERO));
        }
    }
    Err(invalid())
}

/// Validate a `<n> <unit> ago` phrase (compact, lowercased, without `ago`).
fn parse_ago(spec: &str) -> Option<u64> {
    let digits: String = spec.chars().take_while(char::is_ascii_digit).collect();
    let n: u64 = if digits.is_empty() {
        1
    } else {
        digits.parse().ok()?
    };
    let unit = &spec[digits.len()..];
    let _secs = match unit {
        "s" | "sec" | "second" | "seconds" => n,
        "m" | "min" | "minute" | "minutes" => n.checked_mul(60)?,
        "h" | "hr" | "hour" | "hours" => n.checked_mul(3600)?,
        "d" | "day" | "days" => n.checked_mul(86_400)?,
        "w" | "week" | "weeks" => n.checked_mul(7 * 86_400)?,
        _ => return None,
    };
    Some(n)
}

/// Split a clock expression from an optional trailing `today`/`tomorrow`.
fn split_clock_and_day(compact: &str) -> (&str, Option<&str>) {
    let end = compact
        .find(|c: char| !c.is_ascii_digit() && c != ':')
        .unwrap_or(compact.len());
    let (clock, rest) = compact.split_at(end);
    let day = match rest {
        "today" => Some("today"),
        "tomorrow" => Some("tomorrow"),
        _ => None,
    };
    (clock, day)
}

fn parse_clock(spec: &str) -> Option<(u32, u32, u32)> {
    let mut parts = spec.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = match parts.next() {
        Some(sec) => sec.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || h > 23 || m > 59 || s > 59 {
        return None;
    }
    Some((h, m, s))
}

fn parse_offset(offset: &str) -> Option<u64> {
    if offset.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    let mut digits = String::new();
    for ch in offset.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            let n: u64 = digits.parse().ok()?;
            digits.clear();
            let mult = match ch {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86400,
                _ => return None,
            };
            total = total.checked_add(n.checked_mul(mult)?)?;
        }
    }
    if !digits.is_empty() {
        return None;
    }
    Some(total)
}

/// Scheduler for `at` and `repeat` commands, backed by [`JobManager`].
#[derive(Clone)]
pub struct Scheduler {
    jobs: JobManager,
}

impl Scheduler {
    pub fn new(jobs: JobManager) -> Self {
        Self { jobs }
    }

    pub fn jobs(&self) -> &JobManager {
        &self.jobs
    }

    /// Schedule `exec` once after the delay denoted by `time_spec`.
    pub fn at(&self, time_spec: &str, exec: JobExec) -> Result<usize> {
        let delay = parse_time_spec(time_spec)?;
        let label = format!("at {time_spec}");
        let progress_exec: JobExecWithProgress = Arc::new(move |token, _| exec(token));
        Ok(self.jobs.submit_delayed(delay, label, progress_exec))
    }

    /// Schedule `exec` repeatedly every `interval` (first run immediate).
    pub fn repeat(&self, interval: Duration, exec: JobExec) -> usize {
        self.repeat_with_delay(Duration::ZERO, interval, exec)
    }

    /// `repeat [-d delay] <cmd>`: wait `delay` before the first run, then run
    /// every `interval` until cancelled.
    pub fn repeat_with_delay(&self, delay: Duration, interval: Duration, exec: JobExec) -> usize {
        self.repeat_with_count(delay, interval, None, exec)
    }

    /// `repeat [-d delay] [-c count] <cmd>`: bound the number of executions;
    /// `None` repeats until cancelled.
    pub fn repeat_with_count(
        &self,
        delay: Duration,
        interval: Duration,
        count: Option<usize>,
        exec: JobExec,
    ) -> usize {
        let progress_exec: JobExecWithProgress = Arc::new(move |token, _| exec(token));
        self.jobs.submit_repeat_with_count(
            delay,
            interval.max(Duration::from_millis(1)),
            count,
            "repeat",
            progress_exec,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 6, 15, 10, 30, 0).unwrap()
    }

    #[test]
    fn parse_clock_today_and_tomorrow() {
        assert_eq!(
            parse_time_spec_at("10:45", now()).unwrap(),
            Duration::from_secs(15 * 60)
        );
        assert_eq!(
            parse_time_spec_at("10:30:00", now()).unwrap(),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(
            parse_time_spec_at("09:00", now()).unwrap(),
            Duration::from_secs(22 * 3600 + 30 * 60)
        );
    }

    #[test]
    fn parse_offsets() {
        assert_eq!(
            parse_time_spec_at("now+5m", now()).unwrap(),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_time_spec_at("+2h", now()).unwrap(),
            Duration::from_secs(7200)
        );
        assert_eq!(
            parse_time_spec_at("now + 1h30m", now()).unwrap(),
            Duration::from_secs(5400)
        );
        assert_eq!(
            parse_time_spec_at("now+1d", now()).unwrap(),
            Duration::from_secs(86400)
        );
        assert_eq!(parse_time_spec_at("now", now()).unwrap(), Duration::ZERO);
        assert!(parse_time_spec_at("25:00", now()).is_err());
        assert!(parse_time_spec_at("now+3x", now()).is_err());
        assert!(parse_time_spec_at("garbage", now()).is_err());
    }

    #[test]
    fn parse_named_dates_and_negative_offsets() {
        let n = now();
        assert_eq!(parse_time_spec_at("week ago", n).unwrap(), Duration::ZERO);
        assert_eq!(parse_time_spec_at("1 week ago", n).unwrap(), Duration::ZERO);
        assert_eq!(parse_time_spec_at("yesterday", n).unwrap(), Duration::ZERO);
        assert_eq!(parse_time_spec_at("today", n).unwrap(), Duration::ZERO);
        assert_eq!(
            parse_time_spec_at("tomorrow", n).unwrap(),
            Duration::from_secs(86_400)
        );
        assert_eq!(parse_time_spec_at("now-5m", n).unwrap(), Duration::ZERO);
        assert_eq!(parse_time_spec_at("-1h", n).unwrap(), Duration::ZERO);
        assert_eq!(
            parse_time_spec_at("now + 1h30m", n).unwrap(),
            Duration::from_secs(5400)
        );
        assert_eq!(
            parse_time_spec_at("10:45 tomorrow", n).unwrap(),
            Duration::from_secs(24 * 3600 + 15 * 60)
        );
        assert_eq!(
            parse_time_spec_at("10:45 today", n).unwrap(),
            Duration::from_secs(15 * 60)
        );
        assert!(parse_time_spec_at("nonsense ago", n).is_err());
    }

    #[test]
    fn parse_existing_file_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker");
        std::fs::write(&path, b"x").unwrap();
        let mtime: DateTime<Local> = std::fs::metadata(&path).unwrap().modified().unwrap().into();
        let now = mtime - ChronoDuration::seconds(10);
        assert_eq!(
            parse_time_spec_at(path.to_str().unwrap(), now).unwrap(),
            Duration::from_secs(10)
        );
        // A file whose mtime is in the past executes immediately.
        assert_eq!(
            parse_time_spec_at(path.to_str().unwrap(), mtime + ChronoDuration::seconds(10))
                .unwrap(),
            Duration::ZERO
        );
    }
}
