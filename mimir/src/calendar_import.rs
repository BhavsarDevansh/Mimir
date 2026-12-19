//! Turns parsed iCalendar payloads into typed calendar-event records.

use mimir_agency::CalendarEvent;
use mimir_calendar::parse_ical_to_vevents;

/// Parse an `.ics` payload into typed calendar events for `account`.
///
/// Events without a start time are skipped; the caller decides what to do
/// with cancelled events (the importer drops them).
pub fn events_from_ical(ical: &str, account: &str) -> Vec<CalendarEvent> {
    parse_ical_to_vevents(ical)
        .iter()
        .filter_map(|vevent| CalendarEvent::from_vevent(vevent, account, None))
        .collect()
}

/// Split events into importable (non-cancelled) and cancelled counts.
pub fn split_cancelled(events: Vec<CalendarEvent>) -> (Vec<CalendarEvent>, usize) {
    let total = events.len();
    let importable: Vec<CalendarEvent> = events.into_iter().filter(|e| !e.is_cancelled()).collect();
    let cancelled = total - importable.len();
    (importable, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICS: &str = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:e1@example.com\r\n\
SUMMARY:Flight NZ123 to Wellington\r\n\
DTSTART:20261220T090000Z\r\n\
LOCATION:Auckland Airport\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:e2@example.com\r\n\
SUMMARY:Dentist\r\n\
DTSTART:20261221T150000Z\r\n\
STATUS:CANCELLED\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:no-start\r\n\
SUMMARY:Undated\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    #[test]
    fn parses_events_and_skips_undated() {
        let events = events_from_ical(ICS, "personal");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].title, "Flight NZ123 to Wellington");
        assert_eq!(events[0].event_kind, mimir_agency::EventKind::Flight);
        assert_eq!(events[0].id, "calendar:personal:e1@example.com");
        assert_eq!(
            events[0].document_id,
            "mimir:calendar:personal:e1@example.com"
        );
        assert_eq!(events[1].event_kind, mimir_agency::EventKind::Appointment);
    }

    #[test]
    fn cancelled_events_are_split_out() {
        let events = events_from_ical(ICS, "personal");
        let (importable, cancelled) = split_cancelled(events);
        assert_eq!(importable.len(), 1);
        assert_eq!(cancelled, 1);
        assert_eq!(importable[0].title, "Flight NZ123 to Wellington");
    }
}
