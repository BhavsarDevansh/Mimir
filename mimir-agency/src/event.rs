//! Typed calendar-event records: the operational record Mimir keeps for the
//! structured things a rule needs, together with the Hindsight document the
//! same event is retained as.

use chrono::{DateTime, Utc};
use mimir_calendar::RawVEvent;
use mimir_memory::conventions::{document_id, slug, tag};
use mimir_memory::{RetainDoc, RetainItem};
use serde::{Deserialize, Serialize};

/// Coarse event classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A flight-like travel event.
    Flight,
    /// Everything else.
    Appointment,
}

impl EventKind {
    /// Lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flight => "flight",
            Self::Appointment => "appointment",
        }
    }

    /// Parse a lowercase wire value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "flight" => Some(Self::Flight),
            "appointment" => Some(Self::Appointment),
            _ => None,
        }
    }
}

/// Heuristic classification of a calendar event: flights (and other travel
/// with an airport destination) get the travel domain so travel rules pick
/// them up.
pub fn classify_event(title: &str, location: Option<&str>) -> EventKind {
    let hay = format!("{} {}", title, location.unwrap_or_default()).to_ascii_lowercase();
    const FLIGHT_WORDS: &[&str] = &[
        "flight",
        "airport",
        "airlines",
        "boarding",
        "departure",
        "departs",
        "check-in",
        "terminal",
    ];
    if FLIGHT_WORDS.iter().any(|word| hay.contains(word)) {
        EventKind::Flight
    } else {
        EventKind::Appointment
    }
}

/// A CalDAV resource the server reported as deleted since the last sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDeletion {
    /// Source account (matches [`CalendarEvent::account`]).
    pub account: String,
    /// Resource href reported as deleted.
    pub href: String,
}

/// The operational record of a calendar event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    /// Stable id: `<source>:<stable-key>`.
    pub id: String,
    /// The source account name (e.g. `default`, `work`).
    pub account: String,
    /// The source label: `calendar:<account>`.
    pub source: String,
    /// The source item's stable key (VEVENT UID, else a derived key).
    pub key: String,
    /// CalDAV resource href, when the event came from a CalDAV sync.
    ///
    /// The href is how a server reports deletions, so it is kept alongside
    /// the VEVENT-derived identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// The VEVENT UID, if the source had one.
    #[serde(default)]
    pub uid: Option<String>,
    /// Event title.
    pub title: String,
    /// Start time (UTC).
    pub starts_at: DateTime<Utc>,
    /// End time (UTC), if known.
    #[serde(default)]
    pub ends_at: Option<DateTime<Utc>>,
    /// Location, if known.
    #[serde(default)]
    pub location: Option<String>,
    /// Description, if known.
    #[serde(default)]
    pub description: Option<String>,
    /// Status (`CONFIRMED` / `CANCELLED` / …), if known.
    #[serde(default)]
    pub status: Option<String>,
    /// Raw RRULE, if recurring.
    #[serde(default)]
    pub recurrence_rule: Option<String>,
    /// Attendee display names.
    #[serde(default)]
    pub attendees: Vec<String>,
    /// Organizer display name.
    #[serde(default)]
    pub organizer: Option<String>,
    /// Event classification.
    pub event_kind: EventKind,
    /// The document id the event is retained under in memory.
    pub document_id: String,
}

impl CalendarEvent {
    /// Build an operational record from a parsed `VEVENT`.
    ///
    /// `href_fallback` is the CalDAV resource href when the event came from a
    /// sync: it is recorded as the event's `href` (so later deletions can be
    /// matched) and used as key fallback when the VEVENT has no UID. Returns
    /// `None` when the event has no start time (nothing to schedule).
    pub fn from_vevent(
        vevent: &RawVEvent,
        account: &str,
        href_fallback: Option<&str>,
    ) -> Option<Self> {
        let starts_at = vevent.starts_at?;
        let account = slug(account);
        let title = vevent
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(untitled event)".to_string());
        let key = vevent
            .uid
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| href_fallback.map(str::to_string))
            .unwrap_or_else(|| format!("{}-{}", slug(&title), starts_at.timestamp()));
        let source = format!("calendar:{account}");
        let id = format!("{source}:{key}");
        let doc_id = document_id("calendar", &format!("{account}:{key}"));
        let event_kind = classify_event(&title, vevent.location.as_deref());
        Some(Self {
            id,
            account,
            source,
            key,
            href: href_fallback.map(str::to_string),
            uid: vevent.uid.clone(),
            title,
            starts_at,
            ends_at: vevent.ends_at,
            location: vevent.location.clone(),
            description: vevent.description.clone(),
            status: vevent.status.clone(),
            recurrence_rule: vevent.recurrence_rule.clone(),
            attendees: vevent.attendees.clone(),
            organizer: vevent.organizer.clone(),
            event_kind,
            document_id: doc_id,
        })
    }

    /// Whether the event was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.status
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
            .unwrap_or(false)
    }

    /// The tags this event's documents and triggers carry.
    pub fn tags(&self) -> Vec<String> {
        let mut tags = vec![
            tag::SOURCE_CALENDAR.to_string(),
            match self.event_kind {
                EventKind::Flight => tag::DOMAIN_TRAVEL.to_string(),
                EventKind::Appointment => tag::DOMAIN_SCHEDULE.to_string(),
            },
            match self.event_kind {
                EventKind::Flight => tag::KIND_FLIGHT.to_string(),
                EventKind::Appointment => tag::KIND_EVENT.to_string(),
            },
        ];
        for attendee in &self.attendees {
            let entity = tag::entity(attendee);
            if entity != "ent:" && !tags.contains(&entity) {
                tags.push(entity);
            }
        }
        tags
    }

    /// The Hindsight document this event is retained as.
    ///
    /// Content is plain prose about the event only — bookkeeping (ids, kind,
    /// account) lives in metadata, per the retention-hygiene rule.
    pub fn to_retain_doc(&self) -> RetainDoc {
        let mut lines = vec![format!(
            "\"{}\" is scheduled for {}",
            self.title,
            self.starts_at.to_rfc3339()
        )];
        if let Some(ends_at) = self.ends_at {
            lines.push(format!("It ends at {}.", ends_at.to_rfc3339()));
        }
        if let Some(location) = &self.location {
            lines.push(format!("Location: {location}."));
        }
        if !self.attendees.is_empty() {
            lines.push(format!("Attendees: {}.", self.attendees.join(", ")));
        }
        if let Some(organizer) = &self.organizer {
            lines.push(format!("Organizer: {organizer}."));
        }
        if let Some(rule) = &self.recurrence_rule {
            lines.push(format!("Recurrence: {rule}."));
        }
        if let Some(description) = &self.description {
            let trimmed: String = description.trim().chars().take(600).collect();
            if !trimmed.is_empty() {
                lines.push(trimmed);
            }
        }
        let content = lines.join(" ");

        let mut item = RetainItem::new(content)
            .with_context(format!("Calendar event ({})", self.source))
            .with_timestamp(self.starts_at)
            .with_metadata("event_id", self.id.clone())
            .with_metadata("event_kind", self.event_kind.as_str())
            .with_metadata("account", self.account.clone())
            .with_metadata("document_id", self.document_id.clone());
        if let Some(uid) = &self.uid {
            item = item.with_metadata("uid", uid.clone());
        }
        for attendee in &self.attendees {
            item = item.with_entity(attendee.clone());
        }

        let mut doc = RetainDoc::new(self.document_id.clone());
        for t in self.tags() {
            doc = doc.tag(t);
        }
        doc.item(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vevent() -> RawVEvent {
        RawVEvent {
            uid: Some("uid-1".into()),
            summary: Some("Flight NZ123 to Wellington".into()),
            starts_at: Some(
                DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            ends_at: Some(
                DateTime::parse_from_rfc3339("2026-12-20T10:30:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            location: Some("Auckland Airport".into()),
            description: Some("Check in online".into()),
            status: Some("CONFIRMED".into()),
            recurrence_rule: None,
            attendees: vec!["Alice Smith".into()],
            organizer: Some("Air New Zealand".into()),
        }
    }

    #[test]
    fn flight_event_is_classified_and_documented() {
        let event = CalendarEvent::from_vevent(&vevent(), "default", None).unwrap();
        assert_eq!(event.event_kind, EventKind::Flight);
        assert_eq!(event.id, "calendar:default:uid-1");
        assert_eq!(event.document_id, "mimir:calendar:default:uid-1");
        let tags = event.tags();
        assert!(tags.contains(&"src:calendar".to_string()));
        assert!(tags.contains(&"dom:travel".to_string()));
        assert!(tags.contains(&"kind:flight".to_string()));
        assert!(tags.contains(&"ent:alice-smith".to_string()));

        let doc = event.to_retain_doc();
        assert_eq!(doc.document_id, "mimir:calendar:default:uid-1");
        assert_eq!(doc.items.len(), 1);
        let content = &doc.items[0].content;
        assert!(content.contains("Flight NZ123 to Wellington"));
        assert!(content.contains("Location: Auckland Airport"));
        assert!(content.contains("Attendees: Alice Smith"));
        assert!(
            !content.contains("event_kind"),
            "bookkeeping must not be in content"
        );
        assert_eq!(
            doc.items[0].metadata.get("event_kind").map(String::as_str),
            Some("flight")
        );
        assert!(doc.validate().is_ok());
    }

    #[test]
    fn missing_start_yields_none() {
        let mut v = vevent();
        v.starts_at = None;
        assert!(CalendarEvent::from_vevent(&v, "default", None).is_none());
    }

    #[test]
    fn missing_uid_falls_back_to_href_then_derived_key() {
        let mut v = vevent();
        v.uid = None;
        let event = CalendarEvent::from_vevent(&v, "default", Some("/cal/ev1.ics")).unwrap();
        assert_eq!(event.key, "/cal/ev1.ics");
        let derived = CalendarEvent::from_vevent(&v, "default", None).unwrap();
        assert!(derived.key.contains("flight-nz123"));
    }

    #[test]
    fn cancelled_event_is_detected() {
        let mut v = vevent();
        v.status = Some("CANCELLED".into());
        let event = CalendarEvent::from_vevent(&v, "default", None).unwrap();
        assert!(event.is_cancelled());
    }

    #[test]
    fn appointment_classification() {
        assert_eq!(
            classify_event("Dentist", Some("Main Street")),
            EventKind::Appointment
        );
        assert_eq!(
            classify_event("Team offsite", Some("Wellington Airport")),
            EventKind::Flight
        );
    }
}
