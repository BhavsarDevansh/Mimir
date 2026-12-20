//! Turns parsed iCalendar payloads into typed calendar-event records.

use mimir_agency::{CalendarEvent, events_from_vevents};
use mimir_calendar::parse_ical_to_vevents;

/// Parse an `.ics` payload into typed calendar events for `account`.
///
/// Events without a start time are skipped. Recurring series are folded into
/// one record (with EXDATEs and RECURRENCE-ID overrides attached). Cancelled
/// events are kept (marked by [`CalendarEvent::is_cancelled`]) so ingestion
/// can tombstone a stored event that was later cancelled.
pub fn events_from_ical(ical: &str, account: &str) -> Vec<CalendarEvent> {
    events_from_vevents(&parse_ical_to_vevents(ical), account, None)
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
    fn cancelled_events_keep_their_status() {
        let events = events_from_ical(ICS, "personal");
        let cancelled: Vec<&CalendarEvent> = events.iter().filter(|e| e.is_cancelled()).collect();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].title, "Dentist");
        let active: Vec<&CalendarEvent> = events.iter().filter(|e| !e.is_cancelled()).collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].title, "Flight NZ123 to Wellington");
    }
}
