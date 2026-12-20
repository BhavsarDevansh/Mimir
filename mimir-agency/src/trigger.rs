//! Triggers: what wakes the daemon.

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};

/// Where a trigger came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// A timer (scheduler-driven, e.g. an upcoming event).
    Timer,
    /// A connector record (typed, parsed deterministically).
    Connector,
    /// A memory change reported by Hindsight (out-of-band writes included).
    Memory,
    /// An internal reminder came due.
    Reminder,
}

impl TriggerKind {
    /// Lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Connector => "connector",
            Self::Memory => "memory",
            Self::Reminder => "reminder",
        }
    }
}

/// The typed payload a trigger carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerPayload {
    /// A calendar event is coming up.
    EventUpcoming(EventUpcoming),
    /// Something in the memory bank changed.
    MemoryChanged(MemoryChanged),
    /// A timer rule's schedule is due.
    Timer(TimerFired),
    /// An internal reminder came due.
    ReminderDue(ReminderDue),
    /// A new email arrived in an inbox mailbox.
    EmailReceived(EmailReceived),
}

/// Typed payload for a received email.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmailReceived {
    /// Stable email id.
    pub email_id: String,
    /// Account label (e.g. `outlook`).
    pub account: String,
    /// Mailbox name (e.g. `Inbox`).
    pub folder: String,
    /// Subject line.
    pub subject: String,
    /// Sender address.
    pub from_email: String,
    /// Sender display name, if any.
    #[serde(default)]
    pub from_name: Option<String>,
    /// When the message was sent/received (UTC).
    pub received_at: DateTime<Utc>,
    /// Short preview of the body.
    pub snippet: String,
}

/// Typed payload for an internal reminder coming due.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReminderDue {
    /// The reminder's id.
    pub reminder_id: String,
    /// Reminder title.
    pub title: String,
    /// When the reminder was due (UTC).
    pub due_at: DateTime<Utc>,
    /// Optional notes attached to the reminder.
    #[serde(default)]
    pub notes: Option<String>,
    /// Provenance label (`cli`, `tool`, `rule:<name>`, …).
    pub source: String,
    /// Hindsight document the reminder came from, if any.
    #[serde(default)]
    pub source_document: Option<String>,
    /// How many times the user has snoozed it.
    #[serde(default)]
    pub snooze_count: u32,
}

/// Typed payload for a scheduled (timer) trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimerFired {
    /// The rule whose schedule fired (each timer rule gets its own trigger).
    pub rule: String,
    /// The schedule expression as written in the rule.
    pub schedule: String,
    /// The scheduled slot in the user's local time (offset preserved).
    pub scheduled_for: DateTime<FixedOffset>,
}

/// Typed payload for an upcoming calendar event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventUpcoming {
    /// The event's stable id.
    pub event_id: String,
    /// Event title.
    pub title: String,
    /// Start time (UTC).
    pub starts_at: DateTime<Utc>,
    /// End time (UTC), if known.
    #[serde(default)]
    pub ends_at: Option<DateTime<Utc>>,
    /// Where it happens, if known.
    #[serde(default)]
    pub location: Option<String>,
    /// `flight` or `appointment`.
    pub event_kind: String,
    /// Attendee display names.
    #[serde(default)]
    pub attendees: Vec<String>,
    /// The memory document this event was retained as, if any.
    #[serde(default)]
    pub document_id: Option<String>,
}

/// Typed payload for a memory-change notification from Hindsight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryChanged {
    /// Hindsight event type (`retain.completed`, `consolidation.completed`, …).
    pub event: String,
    /// The bank the change happened in.
    pub bank_id: String,
    /// Hindsight operation id, if present.
    #[serde(default)]
    pub operation_id: Option<String>,
    /// Operation status, if present.
    #[serde(default)]
    pub status: Option<String>,
    /// The document involved, if any (retain events carry it).
    #[serde(default)]
    pub document_id: Option<String>,
    /// Tags carried by the event (retain events carry the document's tags).
    #[serde(default)]
    pub tags: Vec<String>,
    /// A short summary of what changed, when the event describes it.
    #[serde(default)]
    pub summary: Option<String>,
}

/// A trigger delivered to the agency engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    /// Unique trigger id.
    pub id: String,
    /// Trigger family.
    pub kind: TriggerKind,
    /// When the trigger occurred.
    pub occurred_at: DateTime<Utc>,
    /// Dedupe key; the ledger ignores a trigger whose key was seen before.
    pub dedupe_key: String,
    /// Tags used by rules to subscribe (e.g. `src:calendar`, `dom:travel`).
    #[serde(default)]
    pub tags: Vec<String>,
    /// The typed payload.
    pub payload: TriggerPayload,
}

impl Trigger {
    /// Build a trigger with a fresh id.
    pub fn new(
        kind: TriggerKind,
        dedupe_key: impl Into<String>,
        occurred_at: DateTime<Utc>,
        tags: Vec<String>,
        payload: TriggerPayload,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            occurred_at,
            dedupe_key: dedupe_key.into(),
            tags,
            payload,
        }
    }

    /// The instant this trigger is anchored to: an upcoming event's start, a
    /// timer's scheduled slot, a reminder's due time, or `None` for memory
    /// changes.
    pub fn anchor(&self) -> Option<DateTime<Utc>> {
        match &self.payload {
            TriggerPayload::EventUpcoming(event) => Some(event.starts_at),
            TriggerPayload::Timer(timer) => Some(timer.scheduled_for.with_timezone(&Utc)),
            TriggerPayload::ReminderDue(reminder) => Some(reminder.due_at),
            TriggerPayload::EmailReceived(email) => Some(email.received_at),
            TriggerPayload::MemoryChanged(_) => None,
        }
    }

    /// A one-line human summary of the trigger, used for default recall
    /// queries and logs.
    pub fn summary(&self) -> String {
        match &self.payload {
            TriggerPayload::EventUpcoming(e) => {
                let mut s = format!("{} at {}", e.title, e.starts_at.to_rfc3339());
                if let Some(location) = &e.location {
                    s.push_str(&format!(", {location}"));
                }
                s
            }
            TriggerPayload::MemoryChanged(m) => {
                let mut s = format!("{} in bank {}", m.event, m.bank_id);
                if let Some(doc) = &m.document_id {
                    s.push_str(&format!(" (document {doc})"));
                }
                s
            }
            TriggerPayload::Timer(t) => format!(
                "timer for rule {} (scheduled {})",
                t.rule,
                t.scheduled_for.to_rfc3339()
            ),
            TriggerPayload::ReminderDue(r) => {
                format!("reminder {} due {}", r.title, r.due_at.to_rfc3339())
            }
            TriggerPayload::EmailReceived(e) => {
                let from = match &e.from_name {
                    Some(name) => format!("{name} <{}>", e.from_email),
                    None => e.from_email.clone(),
                };
                format!("email from {from}: {}", e.subject)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_json_round_trips() {
        let trigger = Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:calendar:default:uid-1",
            chrono::DateTime::parse_from_rfc3339("2026-12-19T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            vec!["src:calendar".into(), "kind:flight".into()],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: chrono::DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: "flight".into(),
                attendees: vec!["Alice".into()],
                document_id: Some("mimir:calendar:default:uid-1".into()),
            }),
        );
        let json = serde_json::to_string(&trigger).unwrap();
        let back: Trigger = serde_json::from_str(&json).unwrap();
        assert_eq!(back, trigger);
        assert!(back.summary().contains("Flight NZ123"));
    }
}
