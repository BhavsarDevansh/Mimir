//! Time source, injectable for deterministic tests.

use chrono::{DateTime, FixedOffset, Local, NaiveTime, Utc};

/// The daemon's clock.
pub trait Clock: Send + Sync {
    /// Current UTC time.
    fn now(&self) -> DateTime<Utc>;
    /// The local UTC offset in seconds (for quiet-hours evaluation).
    fn local_offset_secs(&self) -> i32;

    /// The current local wall-clock time.
    fn local_time(&self) -> NaiveTime {
        let offset = FixedOffset::east_opt(self.local_offset_secs())
            .unwrap_or_else(|| FixedOffset::east_opt(0).expect("zero offset is valid"));
        self.now().with_timezone(&offset).time()
    }
}

/// The system clock (`Utc::now()` + the machine's local offset).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn local_offset_secs(&self) -> i32 {
        Local::now().offset().local_minus_utc()
    }
}

/// A fixed clock for tests.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    now: DateTime<Utc>,
    offset_secs: i32,
}

impl FixedClock {
    /// Create a fixed clock at `now` with a local offset in seconds.
    pub fn new(now: DateTime<Utc>, offset_secs: i32) -> Self {
        Self { now, offset_secs }
    }

    /// Create a fixed clock at `now` with a zero (UTC) offset.
    pub fn utc(now: DateTime<Utc>) -> Self {
        Self::new(now, 0)
    }

    /// Parse an RFC 3339 timestamp into a fixed UTC clock.
    pub fn parse_utc(rfc3339: &str) -> Self {
        let now = DateTime::parse_from_rfc3339(rfc3339)
            .expect("test timestamp is valid RFC 3339")
            .with_timezone(&Utc);
        Self::utc(now)
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }

    fn local_offset_secs(&self) -> i32 {
        self.offset_secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_reports_local_time_from_offset() {
        let clock = FixedClock::new(
            DateTime::parse_from_rfc3339("2026-12-20T06:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
            13 * 3600, // UTC+13 (NZDT)
        );
        assert_eq!(
            clock.local_time(),
            NaiveTime::from_hms_opt(19, 30, 0).unwrap()
        );
    }

    #[test]
    fn system_clock_returns_a_plausible_year() {
        let now = SystemClock.now();
        assert!(now.timestamp() > 0);
    }
}
