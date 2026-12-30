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

/// Parse an `at` time specification into a delay from `now`.
///
/// Supported forms:
/// - `HH:MM` or `HH:MM:SS` (24-hour local time; a time at or before `now` is
///   interpreted as tomorrow),
/// - `now+Ns` / `now+Nm` / `now+Nh` / `now+Nd` (and compound `now+1h30m`),
/// - `+Ns` / `+Nm` / `+Nh` / `+Nd`,
/// - `now` (immediate).
pub fn parse_time_spec(spec: &str) -> Result<Duration> {
    parse_time_spec_at(spec, Local::now())
}

/// Pure variant of [`parse_time_spec`] taking an explicit local timestamp.
pub fn parse_time_spec_at(spec: &str, now: DateTime<Local>) -> Result<Duration> {
    let invalid = || Error::Command(format!("invalid at time specification: {spec}"));
    let compact: String = spec
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact.is_empty() {
        return Err(invalid());
    }
    if compact == "now" {
        return Ok(Duration::ZERO);
    }
    if let Some(offset) = compact
        .strip_prefix("now+")
        .or_else(|| compact.strip_prefix('+'))
    {
        return parse_offset(offset).ok_or_else(invalid);
    }
    if let Some((h, m, s)) = parse_clock(&compact) {
        let date = now.date_naive();
        let local = now
            .timezone()
            .from_local_datetime(&date.and_time(NaiveTime::from_hms_opt(h, m, s).unwrap()))
            .single()
            .ok_or_else(invalid)?;
        let target = if local <= now {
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
    Err(invalid())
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

fn parse_offset(offset: &str) -> Option<Duration> {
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
    Some(Duration::from_secs(total))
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
        let progress_exec: JobExecWithProgress = Arc::new(move |token, _| exec(token));
        self.jobs.submit_repeat(
            delay,
            interval.max(Duration::from_millis(1)),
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
}
