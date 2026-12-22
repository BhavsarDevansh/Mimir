//! iCalendar `VEVENT` parsing.
//!
//! Walks the low-level `icalendar` parser representation directly (the
//! high-level `icalendar::Calendar` is builder-oriented in 0.17.x) and
//! resolves `DTSTART`/`DTEND` to UTC, `TZID`-qualified values included.

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// A parsed `VEVENT`'s intrinsic fields.
///
/// Dates are resolved to UTC at parse time. `attendees` carry display names
/// (the `CN` parameter when present, else the `mailto:` value). The raw
/// `RRULE` string is kept as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVEvent {
    /// `UID` property.
    pub uid: Option<String>,
    /// `SUMMARY` property.
    pub summary: Option<String>,
    /// Parsed `DTSTART` resolved to UTC.
    pub starts_at: Option<DateTime<Utc>>,
    /// Parsed `DTEND` resolved to UTC.
    pub ends_at: Option<DateTime<Utc>>,
    /// `LOCATION` property.
    pub location: Option<String>,
    /// `DESCRIPTION` property.
    pub description: Option<String>,
    /// `STATUS` property (e.g. `CONFIRMED` / `CANCELLED`).
    pub status: Option<String>,
    /// `RRULE` property (recurrence, raw).
    pub recurrence_rule: Option<String>,
    /// `TZID` parameter of `DTSTART`, if present (IANA zone name).
    pub tzid: Option<String>,
    /// `RECURRENCE-ID` resolved to UTC (set on an override VEVENT).
    pub recurrence_id: Option<DateTime<Utc>>,
    /// `EXDATE` values resolved to UTC.
    pub exdates: Vec<DateTime<Utc>>,
    /// Resolved display names of every `ATTENDEE`, in document order.
    pub attendees: Vec<String>,
    /// Resolved display name of the `ORGANIZER`, if present.
    pub organizer: Option<String>,
}

/// Parse an iCalendar payload into one [`RawVEvent`] per `VEVENT`.
///
/// An invalid payload yields an empty vector; malformed individual properties
/// are skipped rather than failing the whole payload.
pub fn parse_ical_to_vevents(ical: &str) -> Vec<RawVEvent> {
    use icalendar::parser::read_calendar;
    let Ok(calendar) = read_calendar(ical) else {
        return Vec::new();
    };
    calendar
        .components
        .iter()
        .filter(|c| c.name.as_str().eq_ignore_ascii_case("VEVENT"))
        .map(|event| {
            // RFC 5545 property names are case-insensitive; `find_prop` in
            // `icalendar` 0.17.x matches case-sensitively, so look the property
            // up by a case-insensitive name over `Component::properties`.
            let find_prop_ci = |key: &str| {
                event
                    .properties
                    .iter()
                    .find(|p| p.name.as_ref().eq_ignore_ascii_case(key))
            };
            let prop_str = |key: &str| find_prop_ci(key).map(|p| p.val.as_str().to_string());
            let tzid_of_prop = |p: &icalendar::parser::Property<'_>| {
                p.params
                    .iter()
                    .find(|q| q.key.as_ref().eq_ignore_ascii_case("TZID"))
                    .and_then(|q| q.val.as_ref().map(|v| v.as_str().to_string()))
            };
            let tzid_of = |key: &str| find_prop_ci(key).and_then(tzid_of_prop);
            let tzid = tzid_of("DTSTART");
            let starts_at = find_prop_ci("DTSTART")
                .and_then(|p| parse_ical_datetime(p.val.as_str(), tzid_of_prop(p).as_deref()));
            let ends_at = find_prop_ci("DTEND")
                .and_then(|p| parse_ical_datetime(p.val.as_str(), tzid_of_prop(p).as_deref()));
            let recurrence_id = find_prop_ci("RECURRENCE-ID")
                .and_then(|p| parse_ical_datetime(p.val.as_str(), tzid_of_prop(p).as_deref()));
            let exdates = event
                .properties
                .iter()
                .filter(|p| p.name.as_ref().eq_ignore_ascii_case("EXDATE"))
                .flat_map(|p| {
                    let prop_tzid = tzid_of_prop(p);
                    p.val
                        .as_str()
                        .split(',')
                        .filter_map(|part| parse_ical_datetime(part.trim(), prop_tzid.as_deref()))
                        .collect::<Vec<_>>()
                })
                .collect();
            let attendees = event
                .properties
                .iter()
                .filter(|p| p.name.as_ref().eq_ignore_ascii_case("ATTENDEE"))
                .filter_map(participant_display)
                .collect();
            let organizer = find_prop_ci("ORGANIZER").and_then(participant_display);
            RawVEvent {
                uid: prop_str("UID"),
                summary: prop_str("SUMMARY"),
                starts_at,
                ends_at,
                location: prop_str("LOCATION"),
                description: prop_str("DESCRIPTION"),
                status: prop_str("STATUS"),
                recurrence_rule: prop_str("RRULE"),
                tzid,
                recurrence_id,
                exdates,
                attendees,
                organizer,
            }
        })
        .collect()
}

/// Parse an iCalendar date-time value into UTC.
///
/// Handles the UTC form (`20250503T090000Z`), `TZID`-qualified local times
/// (via `chrono-tz`, falling back to naive-as-UTC for an unknown zone),
/// floating local times, and all-day dates (`20250503`).
pub fn parse_ical_datetime(value: &str, tzid: Option<&str>) -> Option<DateTime<Utc>> {
    const NAIVE_FMT: &str = "%Y%m%dT%H%M%S";
    const DATE_FMT: &str = "%Y%m%d";

    if let Some(rest) = value.strip_suffix('Z') {
        if let Ok(naive) = NaiveDateTime::parse_from_str(rest, NAIVE_FMT) {
            return Some(naive.and_utc());
        }
    }
    if let Some(tz) = tzid {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, NAIVE_FMT) {
            if let Ok(zone) = tz.parse::<chrono_tz::Tz>() {
                // An ambiguous autumn-fold local time resolves to the earliest
                // offset; a spring-forward gap falls through to naive-as-UTC.
                let local = zone
                    .from_local_datetime(&naive)
                    .single()
                    .or_else(|| zone.from_local_datetime(&naive).earliest());
                if let Some(local) = local {
                    return Some(local.with_timezone(&Utc));
                }
            }
            return Some(naive.and_utc());
        }
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(value, NAIVE_FMT) {
        return Some(naive.and_utc());
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, DATE_FMT) {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Utc.from_local_datetime(&naive).single();
    }
    None
}

/// Render a minimal single-`VEVENT` iCalendar document for CalDAV write-back.
///
/// Times are written in UTC; text properties are escaped per RFC 5545.
pub fn format_vevent(
    uid: &str,
    summary: &str,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    description: Option<&str>,
    location: Option<&str>,
) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//Mimir//EN".to_string(),
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", escape_ical_text(uid)),
        format!("DTSTAMP:{}", Utc::now().format("%Y%m%dT%H%M%SZ")),
        format!("DTSTART:{}", starts_at.format("%Y%m%dT%H%M%SZ")),
        format!("DTEND:{}", ends_at.format("%Y%m%dT%H%M%SZ")),
        format!("SUMMARY:{}", escape_ical_text(summary)),
    ];
    if let Some(location) = location.map(str::trim).filter(|l| !l.is_empty()) {
        lines.push(format!("LOCATION:{}", escape_ical_text(location)));
    }
    if let Some(description) = description.map(str::trim).filter(|d| !d.is_empty()) {
        lines.push(format!("DESCRIPTION:{}", escape_ical_text(description)));
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    format!("{}\r\n", lines.join("\r\n"))
}

fn escape_ical_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
        .replace('\r', "")
}

/// Extract a human display name from an `ATTENDEE`/`ORGANIZER` property.
///
/// Prefers the `CN` ("common name") parameter (surrounding quotes stripped);
/// otherwise strips a `mailto:` scheme from the value.
fn participant_display(prop: &icalendar::parser::Property<'_>) -> Option<String> {
    let cn = prop
        .params
        .iter()
        .find(|p| p.key.as_ref().eq_ignore_ascii_case("CN"))
        .and_then(|p| p.val.as_ref().map(|v| v.as_str().to_string()))
        .map(|s| s.trim_matches('"').to_string())
        .filter(|s| !s.is_empty());
    if let Some(name) = cn {
        return Some(name);
    }
    let val = prop.val.as_str();
    // RFC 3986: the scheme is case-insensitive (`MAILTO:` occurs in the wild).
    let name = val
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("mailto:"))
        .map_or(val, |_| &val[7..])
        .trim();
    let name = name.trim_matches('"');
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:flight-1@example.com\r\n\
SUMMARY:Flight NZ123 to Wellington\r\n\
DTSTART:20261220T090000Z\r\n\
DTEND:20261220T103000Z\r\n\
LOCATION:Wellington Airport\r\n\
DESCRIPTION:Check in online\r\n\
STATUS:CONFIRMED\r\n\
ATTENDEE;CN=Alice Smith:mailto:alice@example.com\r\n\
ATTENDEE:mailto:bob@example.com\r\n\
ORGANIZER;CN=Air New Zealand:mailto:bookings@example.com\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    #[test]
    fn parses_a_complete_vevent() {
        let events = parse_ical_to_vevents(SAMPLE);
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e.uid.as_deref(), Some("flight-1@example.com"));
        assert_eq!(e.summary.as_deref(), Some("Flight NZ123 to Wellington"));
        assert_eq!(
            e.starts_at.unwrap().to_rfc3339(),
            "2026-12-20T09:00:00+00:00"
        );
        assert_eq!(e.ends_at.unwrap().to_rfc3339(), "2026-12-20T10:30:00+00:00");
        assert_eq!(e.location.as_deref(), Some("Wellington Airport"));
        assert_eq!(e.status.as_deref(), Some("CONFIRMED"));
        assert_eq!(
            e.attendees,
            vec!["Alice Smith".to_string(), "bob@example.com".to_string()]
        );
        assert_eq!(e.organizer.as_deref(), Some("Air New Zealand"));
    }

    #[test]
    fn parses_multiple_events_and_ignores_vtodo() {
        let mut ical = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n");
        ical.push_str("BEGIN:VTODO\r\nSUMMARY:Not an event\r\nEND:VTODO\r\n");
        ical.push_str(
            "BEGIN:VEVENT\r\nUID:1\r\nSUMMARY:One\r\nDTSTART:20261220T090000Z\r\nEND:VEVENT\r\n",
        );
        ical.push_str(
            "BEGIN:VEVENT\r\nUID:2\r\nSUMMARY:Two\r\nDTSTART:20261221T090000Z\r\nEND:VEVENT\r\n",
        );
        ical.push_str("END:VCALENDAR\r\n");
        let events = parse_ical_to_vevents(&ical);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].summary.as_deref(), Some("One"));
        assert_eq!(events[1].summary.as_deref(), Some("Two"));
    }

    #[test]
    fn malformed_payload_yields_empty() {
        assert!(parse_ical_to_vevents("not a calendar at all").is_empty());
    }

    #[test]
    fn tzid_qualified_time_resolves_to_utc() {
        let dt = parse_ical_datetime("20250115T090000", Some("America/New_York")).unwrap();
        assert_eq!(dt.to_rfc3339(), "2025-01-15T14:00:00+00:00");
    }

    #[test]
    fn tzid_respects_daylight_saving() {
        let summer = parse_ical_datetime("20250715T090000", Some("America/New_York")).unwrap();
        assert_eq!(summer.to_rfc3339(), "2025-07-15T13:00:00+00:00");
    }

    #[test]
    fn unknown_tzid_falls_back_to_utc() {
        let dt = parse_ical_datetime("20250115T090000", Some("Mars/Olympus")).unwrap();
        assert_eq!(dt.to_rfc3339(), "2025-01-15T09:00:00+00:00");
    }

    #[test]
    fn all_day_date_parses_to_midnight_utc() {
        let dt = parse_ical_datetime("20250115", None).unwrap();
        assert_eq!(dt.to_rfc3339(), "2025-01-15T00:00:00+00:00");
    }

    #[test]
    fn parses_tzid_recurrence_id_and_exdates() {
        let ical = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:series-1\r\n\
SUMMARY:Standup\r\n\
DTSTART;TZID=Pacific/Auckland:20261221T090000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
EXDATE;TZID=Pacific/Auckland:20261228T090000,20270104T090000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:series-1\r\n\
RECURRENCE-ID;TZID=Pacific/Auckland:20270111T090000\r\n\
SUMMARY:Standup (moved)\r\n\
DTSTART;TZID=Pacific/Auckland:20270111T100000\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let events = parse_ical_to_vevents(ical);
        assert_eq!(events.len(), 2);
        let master = &events[0];
        assert_eq!(master.tzid.as_deref(), Some("Pacific/Auckland"));
        assert_eq!(
            master.starts_at.unwrap().to_rfc3339(),
            "2026-12-20T20:00:00+00:00"
        );
        assert_eq!(
            master
                .exdates
                .iter()
                .map(|d| d.to_rfc3339())
                .collect::<Vec<_>>(),
            vec![
                "2026-12-27T20:00:00+00:00".to_string(),
                "2027-01-03T20:00:00+00:00".to_string()
            ]
        );
        let override_event = &events[1];
        assert_eq!(
            override_event.recurrence_id.unwrap().to_rfc3339(),
            "2027-01-10T20:00:00+00:00"
        );
        assert_eq!(override_event.summary.as_deref(), Some("Standup (moved)"));
        assert_eq!(
            override_event.starts_at.unwrap().to_rfc3339(),
            "2027-01-10T21:00:00+00:00"
        );
    }

    #[test]
    fn format_vevent_escapes_text_and_writes_utc_times() {
        let ical = format_vevent(
            "mimir-1",
            "Check in, online; now",
            DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-12-20T09:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
            Some("Line one\nLine two"),
            Some("Flat 2, Lavender Hill; London"),
        );
        assert!(ical.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(ical.ends_with("END:VCALENDAR\r\n"));
        assert!(ical.contains("UID:mimir-1\r\n"));
        assert!(ical.contains("DTSTART:20261220T090000Z\r\n"));
        assert!(ical.contains("DTEND:20261220T093000Z\r\n"));
        assert!(ical.contains("SUMMARY:Check in\\, online\\; now\r\n"));
        assert!(ical.contains("LOCATION:Flat 2\\, Lavender Hill\\; London\r\n"));
        assert!(ical.contains("DESCRIPTION:Line one\\nLine two\r\n"));
    }

    #[test]
    fn format_vevent_omits_blank_location() {
        let ical = format_vevent(
            "mimir-2",
            "Flat viewing",
            DateTime::parse_from_rfc3339("2026-12-22T17:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-12-22T17:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
            None,
            Some("   "),
        );
        assert!(!ical.contains("LOCATION:"));
        assert!(!ical.contains("DESCRIPTION:"));
    }

    #[test]
    fn rrule_and_floating_time_are_read() {
        let ical = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:r1\r\n\
SUMMARY:Standup\r\n\
DTSTART:20261220T093000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let events = parse_ical_to_vevents(ical);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].recurrence_rule.as_deref(),
            Some("FREQ=WEEKLY;BYDAY=MO")
        );
        assert_eq!(
            events[0].starts_at.unwrap().to_rfc3339(),
            "2026-12-20T09:30:00+00:00"
        );
    }
}
