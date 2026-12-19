//! Deterministic firing schedules for timer rules.
//!
//! Two forms are supported: a local wall-clock time on a set of weekdays
//! (`08:00`, `weekdays 08:00`, `mon,thu 18:30`) and a fixed interval aligned
//! to the UTC epoch (`every 6h`). Everything is plain Rust arithmetic — no
//! background timers — so the daemon's scheduler tick decides what is due and
//! the trigger dedupe key guarantees one fire per slot.

use chrono::{
    DateTime, Datelike, Days as ChronoDays, FixedOffset, NaiveTime, TimeZone, Utc, Weekday,
};

/// How long after a wall-clock slot the scheduler still treats it as due.
///
/// A tick inside this window fires the slot; a tick later than this skips it,
/// so a daemon started at 23:50 does not deliver the 08:00 brief.
pub const CLOCK_GRACE_SECS: i64 = 10 * 60;

/// Set of weekdays as a bitmask (bit 0 = Monday … bit 6 = Sunday).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Days(u8);

impl Days {
    /// Every day of the week.
    pub const ALL: Self = Self(0b111_1111);
    /// Monday through Friday.
    pub const WEEKDAYS: Self = Self(0b001_1111);
    /// Saturday and Sunday.
    pub const WEEKENDS: Self = Self(0b110_0000);

    fn of(weekday: Weekday) -> Self {
        Self(1 << weekday.num_days_from_monday())
    }

    /// Whether the set includes `weekday`.
    pub fn contains(self, weekday: Weekday) -> bool {
        self.0 & Self::of(weekday).0 != 0
    }

    fn insert(&mut self, weekday: Weekday) {
        self.0 |= Self::of(weekday).0;
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// A parsed timer schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    /// A local wall-clock time on a set of weekdays (`08:00`,
    /// `weekdays 08:00`, `mon,thu 18:30`).
    Clock {
        /// Local time of day.
        time: NaiveTime,
        /// Days the schedule fires on.
        days: Days,
    },
    /// A fixed interval aligned to the UTC epoch (`every 6h`).
    Interval {
        /// Period in seconds.
        period_secs: i64,
    },
}

impl Schedule {
    /// Parse a schedule expression.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("schedule is empty".into());
        }
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        if tokens[0].eq_ignore_ascii_case("every") {
            if tokens.len() != 2 {
                return Err(format!(
                    "`{raw}`: expected `every <duration>`, e.g. `every 6h`"
                ));
            }
            let duration = humantime::parse_duration(tokens[1])
                .map_err(|e| format!("`{raw}`: invalid duration `{}`: {e}", tokens[1]))?;
            if duration.subsec_nanos() != 0 || duration.as_secs() == 0 {
                return Err(format!(
                    "`{raw}`: interval must be a whole number of seconds, at least 1s"
                ));
            }
            let period_secs = i64::try_from(duration.as_secs())
                .map_err(|_| format!("`{raw}`: interval is too large"))?;
            return Ok(Self::Interval { period_secs });
        }
        let (days, time_token) = match tokens.len() {
            1 => (Days::ALL, tokens[0]),
            2 => (
                parse_days(tokens[0]).map_err(|e| format!("`{raw}`: {e}"))?,
                tokens[1],
            ),
            _ => {
                return Err(format!(
                    "`{raw}`: expected `[days] HH:MM` or `every <duration>`"
                ));
            }
        };
        let time = parse_time(time_token).map_err(|e| format!("`{raw}`: {e}"))?;
        Ok(Self::Clock { time, days })
    }

    /// Latest slot at or before `now` for this schedule.
    pub fn latest_slot(&self, now: DateTime<Utc>, local_offset_secs: i32) -> Option<DateTime<Utc>> {
        match self {
            Self::Interval { period_secs } => {
                let period = *period_secs;
                if period <= 0 {
                    return None;
                }
                let slot = now.timestamp().div_euclid(period) * period;
                Utc.timestamp_opt(slot, 0).single()
            }
            Self::Clock { time, days } => {
                let offset = FixedOffset::east_opt(local_offset_secs)?;
                let local_now = now.with_timezone(&offset);
                for back in 0..=7u64 {
                    let date = local_now
                        .date_naive()
                        .checked_sub_days(ChronoDays::new(back))?;
                    if !days.contains(date.weekday()) {
                        continue;
                    }
                    let local = date.and_time(*time).and_local_timezone(offset).single()?;
                    let slot = local.with_timezone(&Utc);
                    if slot <= now {
                        return Some(slot);
                    }
                }
                None
            }
        }
    }

    /// The slot due at `now`, if any.
    ///
    /// Wall-clock schedules are due only within [`CLOCK_GRACE_SECS`] of the
    /// slot, so a missed time is not fired hours late. Interval schedules are
    /// due throughout their current slot.
    pub fn due_slot(&self, now: DateTime<Utc>, local_offset_secs: i32) -> Option<DateTime<Utc>> {
        let slot = self.latest_slot(now, local_offset_secs)?;
        match self {
            Self::Clock { .. } => {
                if now - slot <= chrono::Duration::seconds(CLOCK_GRACE_SECS) {
                    Some(slot)
                } else {
                    None
                }
            }
            Self::Interval { .. } => Some(slot),
        }
    }
}

fn parse_time(token: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(token, "%H:%M")
        .map_err(|_| format!("invalid time `{token}` (use 24-hour HH:MM)"))
}

fn parse_days(token: &str) -> Result<Days, String> {
    match token.to_ascii_lowercase().as_str() {
        "daily" => return Ok(Days::ALL),
        "weekdays" => return Ok(Days::WEEKDAYS),
        "weekends" => return Ok(Days::WEEKENDS),
        _ => {}
    }
    let mut days = Days(0);
    for part in token.split(',') {
        let weekday = parse_weekday(part.trim()).ok_or_else(|| {
            format!(
                "unknown day `{}` (use mon,tue,wed,thu,fri,sat,sun, weekdays, weekends, or daily)",
                part.trim()
            )
        })?;
        days.insert(weekday);
    }
    if days.is_empty() {
        return Err("no days selected".into());
    }
    Ok(days)
}

fn parse_weekday(name: &str) -> Option<Weekday> {
    match name.to_ascii_lowercase().as_str() {
        "mon" | "monday" => Some(Weekday::Mon),
        "tue" | "tues" | "tuesday" => Some(Weekday::Tue),
        "wed" | "wednesday" => Some(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" => Some(Weekday::Thu),
        "fri" | "friday" => Some(Weekday::Fri),
        "sat" | "saturday" => Some(Weekday::Sat),
        "sun" | "sunday" => Some(Weekday::Sun),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn parse_accepts_clock_and_interval_forms() {
        assert_eq!(
            Schedule::parse("08:00").unwrap(),
            Schedule::Clock {
                time: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
                days: Days::ALL
            }
        );
        assert_eq!(
            Schedule::parse("daily 08:00").unwrap(),
            Schedule::parse("08:00").unwrap()
        );
        assert_eq!(
            Schedule::parse("weekdays 08:30").unwrap(),
            Schedule::Clock {
                time: NaiveTime::from_hms_opt(8, 30, 0).unwrap(),
                days: Days::WEEKDAYS
            }
        );
        assert_eq!(
            Schedule::parse("weekends 10:00").unwrap(),
            Schedule::Clock {
                time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
                days: Days::WEEKENDS
            }
        );
        assert_eq!(
            Schedule::parse("mon,thu 18:30").unwrap(),
            Schedule::Clock {
                time: NaiveTime::from_hms_opt(18, 30, 0).unwrap(),
                days: {
                    let mut d = Days(0);
                    d.insert(Weekday::Mon);
                    d.insert(Weekday::Thu);
                    d
                }
            }
        );
        assert_eq!(
            Schedule::parse("every 6h").unwrap(),
            Schedule::Interval {
                period_secs: 6 * 3600
            }
        );
        assert_eq!(
            Schedule::parse("every 30m").unwrap(),
            Schedule::Interval { period_secs: 1800 }
        );
    }

    #[test]
    fn parse_rejects_bad_expressions() {
        for bad in [
            "",
            "bananas",
            "25:00",
            "08:60",
            "weekdays",
            "funday 08:00",
            "every 0s",
            "every bananas",
            "every 1h 2m",
            "08:00 weekdays",
        ] {
            assert!(
                Schedule::parse(bad).is_err(),
                "`{bad}` should not parse: {:?}",
                Schedule::parse(bad)
            );
        }
    }

    #[test]
    fn daily_clock_is_due_only_within_grace() {
        let schedule = Schedule::parse("08:00").unwrap();
        let slot = at("2026-12-19T08:00:00Z");
        assert_eq!(schedule.due_slot(at("2026-12-19T08:05:00Z"), 0), Some(slot));
        // Exactly at the grace boundary still fires.
        assert_eq!(schedule.due_slot(at("2026-12-19T08:10:00Z"), 0), Some(slot));
        // Later than the grace window is skipped, not fired hours late.
        assert_eq!(schedule.due_slot(at("2026-12-19T08:11:00Z"), 0), None);
        // Before the scheduled time nothing is due.
        assert_eq!(schedule.due_slot(at("2026-12-19T07:59:00Z"), 0), None);
    }

    #[test]
    fn weekday_and_weekend_schedules_skip_other_days() {
        let weekdays = Schedule::parse("weekdays 08:00").unwrap();
        assert_eq!(
            weekdays.due_slot(at("2026-12-21T08:01:00Z"), 0),
            Some(at("2026-12-21T08:00:00Z"))
        );
        // Sunday 20 December 2026 is not a weekday.
        assert_eq!(weekdays.due_slot(at("2026-12-20T08:01:00Z"), 0), None);

        let weekends = Schedule::parse("weekends 10:00").unwrap();
        assert_eq!(
            weekends.due_slot(at("2026-12-20T10:02:00Z"), 0),
            Some(at("2026-12-20T10:00:00Z"))
        );
        assert_eq!(weekends.due_slot(at("2026-12-21T10:02:00Z"), 0), None);
    }

    #[test]
    fn local_offset_shifts_the_clock_slot() {
        let schedule = Schedule::parse("08:00").unwrap();
        let nz_offset = 13 * 3600;
        // 19:05 UTC is 08:05 the next day in UTC+13.
        assert_eq!(
            schedule.due_slot(at("2026-12-19T19:05:00Z"), nz_offset),
            Some(at("2026-12-19T19:00:00Z"))
        );
        // The same instant is 19:05 UTC, long after the UTC 08:00 slot.
        assert_eq!(schedule.due_slot(at("2026-12-19T19:05:00Z"), 0), None);
    }

    #[test]
    fn interval_is_due_throughout_its_slot_and_aligned_to_utc() {
        let schedule = Schedule::parse("every 6h").unwrap();
        assert_eq!(
            schedule.due_slot(at("2026-12-19T07:30:00Z"), 0),
            Some(at("2026-12-19T06:00:00Z"))
        );
        assert_eq!(
            schedule.due_slot(at("2026-12-19T12:00:00Z"), 0),
            Some(at("2026-12-19T12:00:00Z"))
        );
        assert_eq!(
            schedule.due_slot(at("2026-12-19T12:00:00Z"), 5 * 3600),
            Some(at("2026-12-19T12:00:00Z"))
        );
    }
}
