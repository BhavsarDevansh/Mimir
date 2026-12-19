//! Turns upcoming calendar records into `event.upcoming` triggers.

use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::error::AgencyError;
use crate::event::CalendarEvent;
use crate::ledger::Ledger;
use crate::trigger::{EventUpcoming, Trigger, TriggerKind, TriggerPayload};

/// Build the `event.upcoming` trigger for a calendar event.
///
/// The dedupe key is `event.upcoming:<event id>`, so an event only ever
/// produces one upcoming trigger even if the scheduler ticks repeatedly.
pub fn upcoming_event_trigger(event: &CalendarEvent, now: DateTime<Utc>) -> Trigger {
    let payload = TriggerPayload::EventUpcoming(EventUpcoming {
        event_id: event.id.clone(),
        title: event.title.clone(),
        starts_at: event.starts_at,
        ends_at: event.ends_at,
        location: event.location.clone(),
        event_kind: event.event_kind.as_str().to_string(),
        attendees: event.attendees.clone(),
        document_id: Some(event.document_id.clone()),
    });
    Trigger::new(
        TriggerKind::Connector,
        format!("event.upcoming:{}", event.id),
        now,
        event.tags(),
        payload,
    )
}

/// Upcoming events inside the lookahead window as triggers (not yet marked
/// triggered — the caller marks them once submitted).
pub async fn due_event_triggers(
    ledger: &Ledger,
    now: DateTime<Utc>,
    lookahead: Duration,
) -> Result<Vec<Trigger>, AgencyError> {
    let lookahead =
        chrono::Duration::from_std(lookahead).unwrap_or_else(|_| chrono::Duration::hours(24));
    let events = ledger.due_event_triggers(now, now + lookahead).await?;
    Ok(events
        .iter()
        .map(|event| upcoming_event_trigger(event, now))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CalendarEvent;
    use mimir_calendar::RawVEvent;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event(starts: &str) -> CalendarEvent {
        let v = RawVEvent {
            uid: Some("uid-1".into()),
            summary: Some("Flight NZ123".into()),
            starts_at: Some(at(starts)),
            ends_at: None,
            location: Some("Auckland Airport".into()),
            description: None,
            status: None,
            recurrence_rule: None,
            attendees: vec![],
            organizer: None,
        };
        CalendarEvent::from_vevent(&v, "default", None).unwrap()
    }

    #[tokio::test]
    async fn due_event_triggers_returns_events_inside_the_window() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        ledger
            .upsert_event(&event("2026-12-20T09:00:00Z"), now)
            .await
            .unwrap();
        let triggers = due_event_triggers(&ledger, now, Duration::from_secs(24 * 3600))
            .await
            .unwrap();
        assert_eq!(triggers.len(), 1);
        let trigger = &triggers[0];
        assert_eq!(trigger.dedupe_key, "event.upcoming:calendar:default:uid-1");
        assert!(trigger.tags.contains(&"kind:flight".to_string()));
        match &trigger.payload {
            TriggerPayload::EventUpcoming(p) => {
                assert_eq!(p.title, "Flight NZ123");
                assert_eq!(p.event_kind, "flight");
                assert_eq!(p.starts_at, at("2026-12-20T09:00:00Z"));
            }
            other => panic!("expected event_upcoming, got {other:?}"),
        }
    }
}
