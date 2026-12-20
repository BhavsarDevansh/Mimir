//! A small deterministic RRULE expander for calendar recurrences.
//!
//! Supported subset: `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY`, `INTERVAL`,
//! `COUNT`, `UNTIL`, `BYDAY` (plain weekday codes), `BYMONTHDAY`, `BYMONTH`,
//! and `WKST`. Unsupported parts (`BYSETPOS`, `BYWEEKNO`, ordinal `BYDAY`
//! such as `2MO`, …) are rejected by [`parse_rrule`] so callers can fall back
//! to treating the event as a single occurrence.
//!
//! Expansion is timezone-aware: when the event carries a `TZID`, candidates
//! are generated in that zone's local wall time and converted to UTC, so a
//! 09:00 meeting stays at 09:00 local across daylight-saving changes. It is
//! also bounded: at most [`MAX_OCCURRENCES_PER_WINDOW`] occurrences are
//! returned and at most 20,000 periods are examined.

use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday,
};

/// Maximum occurrences returned for one expansion window.
pub const MAX_OCCURRENCES_PER_WINDOW: usize = 256;
/// Maximum periods examined in one expansion.
const MAX_PERIODS: usize = 20_000;

/// Recurrence frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freq {
    /// Every `interval` days.
    Daily,
    /// Every `interval` weeks.
    Weekly,
    /// Every `interval` months.
    Monthly,
    /// Every `interval` years.
    Yearly,
}

/// A parsed, supported `RRULE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RRule {
    /// Base frequency.
    pub freq: Freq,
    /// Period step (at least 1).
    pub interval: u32,
    /// Stop after this many occurrences (counted from `DTSTART`).
    pub count: Option<u32>,
    /// Inclusive UTC end bound.
    pub until: Option<DateTime<Utc>>,
    /// Weekday filter / expansion days.
    pub by_day: Vec<Weekday>,
    /// Month-day values (`1..=31`, or negative from the end of the month).
    pub by_month_day: Vec<i8>,
    /// Month values (`1..=12`).
    pub by_month: Vec<u8>,
    /// Week start day for `WEEKLY` intervals.
    pub week_start: Weekday,
}

impl RRule {
    /// Expand occurrences whose UTC instant lies in `[from, to]`, inclusive.
    ///
    /// `timezone` is the event's `TZID` (an IANA zone name); when it is absent
    /// or unparseable, wall-clock arithmetic is done in UTC.
    pub fn occurrences_between(
        &self,
        dtstart: DateTime<Utc>,
        timezone: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Vec<DateTime<Utc>> {
        if to < from || to < dtstart {
            return Vec::new();
        }
        let zone: Option<chrono_tz::Tz> = timezone.and_then(|z| z.parse().ok());
        let local = |instant: DateTime<Utc>| match zone {
            Some(zone) => instant.with_timezone(&zone).naive_local(),
            None => instant.naive_utc(),
        };
        let dt_local = local(dtstart);
        let start_date = dt_local.date();
        let start_time = dt_local.time();

        // Without COUNT there is no need to walk periods from the start of a
        // long-running series; start one period before the window.
        let start_period: u64 = if self.count.is_some() {
            0
        } else {
            let from_date = local(from).date();
            let approx = match self.freq {
                Freq::Daily => from_date
                    .signed_duration_since(start_date)
                    .num_days()
                    .max(0) as u64,
                Freq::Weekly => {
                    (from_date
                        .signed_duration_since(start_date)
                        .num_days()
                        .max(0) as u64)
                        / 7
                }
                Freq::Monthly => {
                    let months = i64::from(from_date.year() - start_date.year()) * 12
                        + i64::from(from_date.month())
                        - i64::from(start_date.month());
                    months.max(0) as u64
                }
                Freq::Yearly => i64::from(from_date.year() - start_date.year()).max(0) as u64,
            };
            (approx / u64::from(self.interval.max(1))).saturating_sub(1)
        };

        let mut out: Vec<DateTime<Utc>> = Vec::new();
        let mut emitted: u64 = 0;
        let mut period = start_period;
        let end_period = start_period.saturating_add(MAX_PERIODS as u64);
        while period < end_period {
            if out.len() >= MAX_OCCURRENCES_PER_WINDOW {
                break;
            }
            let Some(candidates) = self.period_candidates(start_date, start_time, period) else {
                break;
            };
            let mut past_limit = false;
            for naive in candidates {
                let Some(occ) = local_to_utc(naive, zone) else {
                    continue;
                };
                if occ < dtstart {
                    continue;
                }
                if let Some(until) = self.until {
                    if occ > until {
                        past_limit = true;
                        break;
                    }
                }
                emitted += 1;
                if let Some(count) = self.count {
                    if emitted > u64::from(count) {
                        past_limit = true;
                        break;
                    }
                }
                if occ > to {
                    past_limit = true;
                    break;
                }
                if occ >= from {
                    out.push(occ);
                    if out.len() >= MAX_OCCURRENCES_PER_WINDOW {
                        return out;
                    }
                }
            }
            if past_limit {
                break;
            }
            period += 1;
        }
        out
    }

    /// All candidate local datetimes for one period, sorted ascending.
    fn period_candidates(
        &self,
        start_date: NaiveDate,
        start_time: NaiveTime,
        period: u64,
    ) -> Option<Vec<NaiveDateTime>> {
        let step = u64::from(self.interval.max(1));
        let offset = period.checked_mul(step)?;
        match self.freq {
            Freq::Daily => {
                let days = i64::try_from(offset).ok()?;
                let date = start_date.checked_add_signed(Duration::days(days))?;
                Some(vec![date.and_time(start_time)])
            }
            Freq::Weekly => {
                let back = days_since_week_start(start_date.weekday(), self.week_start);
                let base_week_start =
                    start_date.checked_sub_signed(Duration::days(i64::from(back)))?;
                let weeks = i64::try_from(offset.checked_mul(7)?).ok()?;
                let week_start = base_week_start.checked_add_signed(Duration::days(weeks))?;
                let days: Vec<Weekday> = if self.by_day.is_empty() {
                    vec![start_date.weekday()]
                } else {
                    self.by_day.clone()
                };
                let mut dates = Vec::with_capacity(days.len());
                for day in days {
                    let pos = days_since_week_start(day, self.week_start) as i64;
                    let date = week_start.checked_add_signed(Duration::days(pos))?;
                    dates.push(date.and_time(start_time));
                }
                dates.sort_unstable();
                dates.dedup();
                Some(dates)
            }
            Freq::Monthly => {
                let base = i64::from(start_date.year()) * 12 + i64::from(start_date.month()) - 1;
                let total = base.checked_add(i64::try_from(offset).ok()?)?;
                let year = i32::try_from(total.div_euclid(12)).ok()?;
                let month = u32::try_from(total.rem_euclid(12) + 1).ok()?;
                if !self.by_month.is_empty() && !self.by_month.contains(&(month as u8)) {
                    return Some(Vec::new());
                }
                month_candidates(year, month, start_date, start_time, self)
            }
            Freq::Yearly => {
                let year = start_date.year().checked_add(i32::try_from(offset).ok()?)?;
                let months: Vec<u32> = if !self.by_month.is_empty() {
                    let mut months: Vec<u32> =
                        self.by_month.iter().map(|m| u32::from(*m)).collect();
                    months.sort_unstable();
                    months.dedup();
                    months
                } else if !self.by_day.is_empty() && self.by_month_day.is_empty() {
                    (1..=12).collect()
                } else {
                    vec![start_date.month()]
                };
                let mut dates = Vec::new();
                for month in months {
                    if let Some(candidates) =
                        month_candidates(year, month, start_date, start_time, self)
                    {
                        dates.extend(candidates);
                    }
                }
                dates.sort_unstable();
                dates.dedup();
                Some(dates)
            }
        }
    }
}

/// Candidate datetimes for one month of a `MONTHLY`/`YEARLY` rule.
fn month_candidates(
    year: i32,
    month: u32,
    start_date: NaiveDate,
    start_time: NaiveTime,
    rule: &RRule,
) -> Option<Vec<NaiveDateTime>> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let next_first = if month == 12 {
        NaiveDate::from_ymd_opt(year.checked_add(1)?, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last_day = u32::try_from(next_first.signed_duration_since(first).num_days()).ok()?;
    let mut days: Vec<u32> = Vec::new();
    if !rule.by_month_day.is_empty() {
        for day in &rule.by_month_day {
            let resolved = if *day > 0 {
                i64::from(*day)
            } else {
                i64::from(last_day) + 1 + i64::from(*day)
            };
            if (1..=i64::from(last_day)).contains(&resolved) {
                let resolved = resolved as u32;
                let date = first.with_day(resolved)?;
                if rule.by_day.is_empty() || rule.by_day.contains(&date.weekday()) {
                    days.push(resolved);
                }
            }
        }
    } else if !rule.by_day.is_empty() {
        for day in 1..=last_day {
            let date = first.with_day(day)?;
            if rule.by_day.contains(&date.weekday()) {
                days.push(day);
            }
        }
    } else {
        let day = start_date.day();
        if day <= last_day {
            days.push(day);
        }
    }
    days.sort_unstable();
    days.dedup();
    Some(
        days.into_iter()
            .filter_map(|day| first.with_day(day).map(|date| date.and_time(start_time)))
            .collect(),
    )
}

fn days_since_week_start(day: Weekday, week_start: Weekday) -> u32 {
    (day.num_days_from_monday() + 7 - week_start.num_days_from_monday()) % 7
}

fn local_to_utc(naive: NaiveDateTime, zone: Option<chrono_tz::Tz>) -> Option<DateTime<Utc>> {
    match zone {
        Some(zone) => zone
            .from_local_datetime(&naive)
            .single()
            .or_else(|| zone.from_local_datetime(&naive).earliest())
            .map(|local| local.with_timezone(&Utc)),
        None => Some(naive.and_utc()),
    }
}

/// Parse an `RRULE` value into the supported subset.
///
/// Returns an error for malformed values and for valid-but-unsupported parts
/// so the caller can fall back predictably.
pub fn parse_rrule(raw: &str) -> Result<RRule, String> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut count = None;
    let mut until = None;
    let mut by_day: Vec<Weekday> = Vec::new();
    let mut by_month_day = Vec::new();
    let mut by_month = Vec::new();
    let mut week_start = Weekday::Mon;

    for part in raw.trim().split(';').filter(|p| !p.trim().is_empty()) {
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!("invalid RRULE part `{part}`"));
        };
        let key = key.trim().to_ascii_uppercase();
        let value = value.trim();
        match key.as_str() {
            "FREQ" => {
                freq = Some(match value.to_ascii_uppercase().as_str() {
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    other => return Err(format!("unsupported FREQ `{other}`")),
                });
            }
            "INTERVAL" => {
                interval = value
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("invalid INTERVAL `{value}`"))?;
            }
            "COUNT" => {
                count = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n >= 1)
                        .ok_or_else(|| format!("invalid COUNT `{value}`"))?,
                );
            }
            "UNTIL" => {
                until = Some(parse_until(value).ok_or_else(|| format!("invalid UNTIL `{value}`"))?);
            }
            "BYDAY" => {
                for code in value.split(',').map(str::trim) {
                    let day = parse_weekday_code(code)
                        .ok_or_else(|| format!("unsupported BYDAY `{code}`"))?;
                    if !by_day.contains(&day) {
                        by_day.push(day);
                    }
                }
            }
            "BYMONTHDAY" => {
                for token in value.split(',').map(str::trim) {
                    let day: i8 = token
                        .parse()
                        .map_err(|_| format!("invalid BYMONTHDAY `{token}`"))?;
                    if day == 0 || !(-31..=31).contains(&day) {
                        return Err(format!("invalid BYMONTHDAY `{token}`"));
                    }
                    by_month_day.push(day);
                }
            }
            "BYMONTH" => {
                for token in value.split(',').map(str::trim) {
                    let month: u8 = token
                        .parse()
                        .map_err(|_| format!("invalid BYMONTH `{token}`"))?;
                    if !(1..=12).contains(&month) {
                        return Err(format!("invalid BYMONTH `{token}`"));
                    }
                    by_month.push(month);
                }
            }
            "WKST" => {
                week_start =
                    parse_weekday_code(value).ok_or_else(|| format!("invalid WKST `{value}`"))?;
            }
            other => return Err(format!("unsupported RRULE part `{other}`")),
        }
    }
    let freq = freq.ok_or_else(|| "RRULE is missing FREQ".to_string())?;
    Ok(RRule {
        freq,
        interval,
        count,
        until,
        by_day,
        by_month_day,
        by_month,
        week_start,
    })
}

fn parse_until(value: &str) -> Option<DateTime<Utc>> {
    const DATETIME_FMT: &str = "%Y%m%dT%H%M%S";
    let value = value.trim();
    if let Some(rest) = value.strip_suffix('Z') {
        if let Ok(naive) = NaiveDateTime::parse_from_str(rest, DATETIME_FMT) {
            return Some(naive.and_utc());
        }
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(value, DATETIME_FMT) {
        return Some(naive.and_utc());
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y%m%d") {
        // A date-only UNTIL includes that whole day.
        return Some(date.and_hms_opt(23, 59, 59)?.and_utc());
    }
    None
}

fn parse_weekday_code(code: &str) -> Option<Weekday> {
    match code.trim().to_ascii_uppercase().as_str() {
        "MO" => Some(Weekday::Mon),
        "TU" => Some(Weekday::Tue),
        "WE" => Some(Weekday::Wed),
        "TH" => Some(Weekday::Thu),
        "FR" => Some(Weekday::Fri),
        "SA" => Some(Weekday::Sat),
        "SU" => Some(Weekday::Sun),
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

    fn expand(raw: &str, dtstart: &str, from: &str, to: &str) -> Vec<String> {
        let rule = parse_rrule(raw).unwrap();
        rule.occurrences_between(at(dtstart), None, at(from), at(to))
            .into_iter()
            .map(|d| d.to_rfc3339())
            .collect()
    }

    #[test]
    fn parse_accepts_supported_parts_and_rejects_others() {
        let rule = parse_rrule("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;WKST=SU").unwrap();
        assert_eq!(rule.freq, Freq::Weekly);
        assert_eq!(rule.interval, 2);
        assert_eq!(rule.by_day, vec![Weekday::Mon, Weekday::Wed]);
        assert_eq!(rule.week_start, Weekday::Sun);

        let rule = parse_rrule("FREQ=MONTHLY;BYMONTHDAY=1,-1;BYMONTH=1,7;COUNT=5").unwrap();
        assert_eq!(rule.by_month_day, vec![1, -1]);
        assert_eq!(rule.by_month, vec![1, 7]);
        assert_eq!(rule.count, Some(5));

        let rule = parse_rrule("FREQ=DAILY;UNTIL=20261231T235959Z").unwrap();
        assert_eq!(rule.until, Some(at("2026-12-31T23:59:59Z")));

        for bad in [
            "",
            "DAILY",
            "FREQ=HOURLY",
            "FREQ=DAILY;INTERVAL=0",
            "FREQ=DAILY;COUNT=0",
            "FREQ=WEEKLY;BYDAY=2MO",
            "FREQ=WEEKLY;BYSETPOS=1",
            "FREQ=DAILY;BYHOUR=9",
            "FREQ=MONTHLY;BYMONTHDAY=0",
            "FREQ=MONTHLY;BYMONTH=13",
            "FREQ=DAILY;UNTIL=bananas",
        ] {
            assert!(parse_rrule(bad).is_err(), "`{bad}` should fail");
        }
    }

    #[test]
    fn daily_with_interval_and_count() {
        assert_eq!(
            expand(
                "FREQ=DAILY;INTERVAL=2",
                "2026-12-20T09:00:00Z",
                "2026-12-20T09:00:00Z",
                "2026-12-26T09:00:00Z"
            ),
            vec![
                "2026-12-20T09:00:00+00:00",
                "2026-12-22T09:00:00+00:00",
                "2026-12-24T09:00:00+00:00",
                "2026-12-26T09:00:00+00:00",
            ]
        );
        assert_eq!(
            expand(
                "FREQ=DAILY;COUNT=3",
                "2026-12-20T09:00:00Z",
                "2026-12-20T00:00:00Z",
                "2026-12-31T00:00:00Z"
            ),
            vec![
                "2026-12-20T09:00:00+00:00",
                "2026-12-21T09:00:00+00:00",
                "2026-12-22T09:00:00+00:00",
            ]
        );
    }

    #[test]
    fn weekly_by_day_expands_selected_weekdays() {
        // DTSTART is Monday 21 December 2026.
        assert_eq!(
            expand(
                "FREQ=WEEKLY;BYDAY=MO,WE",
                "2026-12-21T09:00:00Z",
                "2026-12-21T00:00:00Z",
                "2027-01-03T23:59:59Z"
            ),
            vec![
                "2026-12-21T09:00:00+00:00",
                "2026-12-23T09:00:00+00:00",
                "2026-12-28T09:00:00+00:00",
                "2026-12-30T09:00:00+00:00",
            ]
        );
    }

    #[test]
    fn until_is_inclusive() {
        assert_eq!(
            expand(
                "FREQ=DAILY;UNTIL=20261222T090000Z",
                "2026-12-20T09:00:00Z",
                "2026-12-20T00:00:00Z",
                "2026-12-31T00:00:00Z"
            ),
            vec![
                "2026-12-20T09:00:00+00:00",
                "2026-12-21T09:00:00+00:00",
                "2026-12-22T09:00:00+00:00",
            ]
        );
    }

    #[test]
    fn monthly_by_month_day_skips_months_without_the_day() {
        assert_eq!(
            expand(
                "FREQ=MONTHLY;BYMONTHDAY=31",
                "2026-01-31T08:00:00Z",
                "2026-01-01T00:00:00Z",
                "2026-05-01T00:00:00Z"
            ),
            vec!["2026-01-31T08:00:00+00:00", "2026-03-31T08:00:00+00:00",]
        );
        assert_eq!(
            expand(
                "FREQ=MONTHLY;BYMONTHDAY=-1",
                "2026-01-31T08:00:00Z",
                "2026-01-01T00:00:00Z",
                "2026-04-01T00:00:00Z"
            ),
            vec![
                "2026-01-31T08:00:00+00:00",
                "2026-02-28T08:00:00+00:00",
                "2026-03-31T08:00:00+00:00",
            ]
        );
    }

    #[test]
    fn yearly_leap_day_skips_non_leap_years() {
        assert_eq!(
            expand(
                "FREQ=YEARLY",
                "2024-02-29T12:00:00Z",
                "2024-01-01T00:00:00Z",
                "2028-12-31T00:00:00Z"
            ),
            vec!["2024-02-29T12:00:00+00:00", "2028-02-29T12:00:00+00:00",]
        );
    }

    #[test]
    fn tzid_expansion_keeps_local_time_across_dst() {
        // UK clocks go forward on Sunday 29 March 2026. A Monday 09:00
        // Europe/London meeting is 09:00Z before and 08:00Z after.
        let rule = parse_rrule("FREQ=WEEKLY;BYDAY=MO").unwrap();
        let occurrences = rule.occurrences_between(
            at("2026-03-23T09:00:00Z"),
            Some("Europe/London"),
            at("2026-03-20T00:00:00Z"),
            at("2026-04-05T00:00:00Z"),
        );
        let rendered: Vec<String> = occurrences.iter().map(|d| d.to_rfc3339()).collect();
        assert_eq!(
            rendered,
            vec!["2026-03-23T09:00:00+00:00", "2026-03-30T08:00:00+00:00",]
        );
    }

    #[test]
    fn long_running_series_fast_forwards_to_the_window() {
        // Started in 2020; asking about a 2026 window must still be exact.
        assert_eq!(
            expand(
                "FREQ=DAILY",
                "2020-01-01T08:00:00Z",
                "2026-12-20T00:00:00Z",
                "2026-12-22T23:59:59Z"
            ),
            vec![
                "2026-12-20T08:00:00+00:00",
                "2026-12-21T08:00:00+00:00",
                "2026-12-22T08:00:00+00:00",
            ]
        );
    }
}
