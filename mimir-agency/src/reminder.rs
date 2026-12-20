//! Internal reminders: Mimir's own scheduler items.
//!
//! Reminders are operational state (what to nudge the user about and when),
//! stored in the ledger — never knowledge. A reminder is created by the CLI,
//! by the typed `create_reminder` tool during an agent run, or later by a
//! connector (an email saying tickets go on sale in three days). When it comes
//! due the scheduler emits a `reminder.due` trigger and marks it fired; the
//! user can snooze it (which re-arms it at a new due time) or mark it done.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::AgencyError;

/// Maximum reminder title length (characters).
pub const MAX_REMINDER_TITLE_CHARS: usize = 200;
/// Maximum reminder notes length (characters).
pub const MAX_REMINDER_NOTES_CHARS: usize = 2000;
/// Maximum length of the source / provenance label.
pub const MAX_REMINDER_SOURCE_CHARS: usize = 64;
/// Maximum length of a referenced Hindsight document id.
pub const MAX_REMINDER_DOCUMENT_CHARS: usize = 200;
/// Furthest ahead a reminder may be scheduled (5 years).
pub const MAX_REMINDER_HORIZON_DAYS: i64 = 5 * 365;
/// How far in the past a due time may be when a reminder is created.
pub const REMINDER_PAST_GRACE_MINUTES: i64 = 60;

/// Lifecycle of a reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderStatus {
    /// Waiting for its due time.
    Pending,
    /// Its due trigger was emitted; it has not been closed yet.
    Fired,
    /// The user marked it done.
    Done,
    /// The user cancelled it.
    Cancelled,
}

impl ReminderStatus {
    /// Wire value stored in SQLite and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fired => "fired",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse a stored wire value.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "fired" => Some(Self::Fired),
            "done" => Some(Self::Done),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Whether the reminder is still open (pending or fired).
    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Fired)
    }
}

/// A reminder the user asked Mimir to surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reminder {
    /// Reminder id (UUID).
    pub id: String,
    /// Short title shown in the notification.
    pub title: String,
    /// Optional longer notes.
    #[serde(default)]
    pub notes: Option<String>,
    /// When it is due (UTC).
    pub due_at: DateTime<Utc>,
    /// Current lifecycle status.
    pub status: ReminderStatus,
    /// Where it came from (`cli`, `tool`, `rule:<name>`, `email`, …).
    pub source: String,
    /// Hindsight document this reminder came from, if any (provenance).
    #[serde(default)]
    pub source_document: Option<String>,
    /// When the reminder was created.
    pub created_at: DateTime<Utc>,
    /// When the reminder last changed.
    pub updated_at: DateTime<Utc>,
    /// When its due trigger was emitted, if it has fired.
    #[serde(default)]
    pub fired_at: Option<DateTime<Utc>>,
    /// How many times the user has snoozed it.
    pub snooze_count: u32,
}

impl Reminder {
    /// Validate and build a pending reminder due at `due_at`.
    ///
    /// Bounds the title, notes, provenance label and due time so neither the
    /// CLI nor the model can store unbounded text or an absurd schedule.
    pub fn new(
        title: &str,
        due_at: DateTime<Utc>,
        source: &str,
        notes: Option<&str>,
        source_document: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Self, AgencyError> {
        Self::build(title, due_at, source, notes, source_document, now, false)
    }

    /// Build a reminder from an approved proposal. The due time may already
    /// have passed while the user was deciding; such a reminder is created
    /// as pending and fires on the next scheduler tick instead of being
    /// rejected.
    pub fn from_proposal(
        title: &str,
        due_at: DateTime<Utc>,
        source: &str,
        notes: Option<&str>,
        source_document: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Self, AgencyError> {
        Self::build(title, due_at, source, notes, source_document, now, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        title: &str,
        due_at: DateTime<Utc>,
        source: &str,
        notes: Option<&str>,
        source_document: Option<&str>,
        now: DateTime<Utc>,
        allow_past_due: bool,
    ) -> Result<Self, AgencyError> {
        let title = validate_text(title, MAX_REMINDER_TITLE_CHARS, "reminder title")?;
        let notes = match notes.map(str::trim).filter(|value| !value.is_empty()) {
            Some(notes) => Some(validate_text(
                notes,
                MAX_REMINDER_NOTES_CHARS,
                "reminder notes",
            )?),
            None => None,
        };
        let source = validate_text(source, MAX_REMINDER_SOURCE_CHARS, "reminder source")?;
        let source_document = match source_document.map(str::trim).filter(|v| !v.is_empty()) {
            Some(doc) => Some(validate_text(
                doc,
                MAX_REMINDER_DOCUMENT_CHARS,
                "reminder source_document",
            )?),
            None => None,
        };
        if allow_past_due {
            if due_at > now + TimeDelta::days(MAX_REMINDER_HORIZON_DAYS) {
                return Err(AgencyError::InvalidInput(
                    "reminder due time is more than five years ahead".into(),
                ));
            }
        } else {
            validate_due_at(due_at, now)?;
        }
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            title,
            notes,
            due_at,
            status: ReminderStatus::Pending,
            source,
            source_document,
            created_at: now,
            updated_at: now,
            fired_at: None,
            snooze_count: 0,
        })
    }

    /// Whether the reminder is still open (pending or fired).
    pub fn is_open(&self) -> bool {
        self.status.is_open()
    }
}

fn validate_text(raw: &str, max_chars: usize, label: &str) -> Result<String, AgencyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgencyError::InvalidInput(format!("{label} is empty")));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(AgencyError::InvalidInput(format!(
            "{label} contains control characters"
        )));
    }
    if trimmed.chars().count() > max_chars {
        return Err(AgencyError::InvalidInput(format!(
            "{label} is longer than {max_chars} characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Check that a due time is plausible relative to `now`.
pub fn validate_due_at(due_at: DateTime<Utc>, now: DateTime<Utc>) -> Result<(), AgencyError> {
    let earliest = now - TimeDelta::minutes(REMINDER_PAST_GRACE_MINUTES);
    if due_at < earliest {
        return Err(AgencyError::InvalidInput(format!(
            "reminder due time {} is in the past",
            due_at.to_rfc3339()
        )));
    }
    if due_at > now + TimeDelta::days(MAX_REMINDER_HORIZON_DAYS) {
        return Err(AgencyError::InvalidInput(
            "reminder due time is more than five years ahead".into(),
        ));
    }
    Ok(())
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
    fn status_round_trips() {
        for status in [
            ReminderStatus::Pending,
            ReminderStatus::Fired,
            ReminderStatus::Done,
            ReminderStatus::Cancelled,
        ] {
            assert_eq!(ReminderStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(ReminderStatus::parse("bogus"), None);
        assert!(ReminderStatus::Pending.is_open());
        assert!(ReminderStatus::Fired.is_open());
        assert!(!ReminderStatus::Done.is_open());
        assert!(!ReminderStatus::Cancelled.is_open());
    }

    #[test]
    fn new_reminder_trims_and_defaults() {
        let now = at("2026-12-20T12:00:00Z");
        let reminder = Reminder::new(
            "  Check visa  ",
            at("2026-12-23T09:00:00Z"),
            "tool",
            Some("  "),
            None,
            now,
        )
        .unwrap();
        assert_eq!(reminder.title, "Check visa");
        assert_eq!(reminder.notes, None);
        assert_eq!(reminder.status, ReminderStatus::Pending);
        assert_eq!(reminder.snooze_count, 0);
        assert!(reminder.is_open());
        let json = serde_json::to_string(&reminder).unwrap();
        let back: Reminder = serde_json::from_str(&json).unwrap();
        assert_eq!(back, reminder);
    }

    #[test]
    fn from_proposal_accepts_an_overdue_due_time_but_keeps_bounds() {
        let now = at("2026-12-20T12:00:00Z");
        let overdue = at("2026-12-20T10:00:00Z");
        // Direct creation rejects a two-hour-old due time.
        assert!(matches!(
            Reminder::new("Late reminder", overdue, "tool", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        // An approved proposal may be overdue while the user was deciding.
        let reminder =
            Reminder::from_proposal("Late reminder", overdue, "rule:x", None, None, now).unwrap();
        assert_eq!(reminder.due_at, overdue);
        assert_eq!(reminder.status, ReminderStatus::Pending);
        // Still bounded: invalid text and far-future times are rejected.
        assert!(Reminder::from_proposal("", overdue, "rule:x", None, None, now).is_err());
        assert!(
            Reminder::from_proposal(
                "Too far",
                now + TimeDelta::days(MAX_REMINDER_HORIZON_DAYS + 1),
                "rule:x",
                None,
                None,
                now
            )
            .is_err()
        );
    }

    #[test]
    fn new_reminder_rejects_invalid_input() {
        let now = at("2026-12-20T12:00:00Z");
        let due = at("2026-12-21T12:00:00Z");
        assert!(matches!(
            Reminder::new("  ", due, "cli", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        assert!(matches!(
            Reminder::new("x".repeat(201).as_str(), due, "cli", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        assert!(matches!(
            Reminder::new("Bad\nline", due, "cli", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        assert!(matches!(
            Reminder::new("Title", due, "", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        // Notes bound.
        assert!(matches!(
            Reminder::new("Title", due, "cli", Some(&"n".repeat(2001)), None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        // Past due times beyond the grace window are rejected.
        assert!(matches!(
            Reminder::new("Title", now - TimeDelta::hours(2), "cli", None, None, now),
            Err(AgencyError::InvalidInput(_))
        ));
        // A slightly stale due time is accepted (it fires on the next tick).
        assert!(
            Reminder::new("Title", now - TimeDelta::minutes(5), "cli", None, None, now).is_ok()
        );
        // More than five years ahead is rejected.
        assert!(matches!(
            Reminder::new(
                "Title",
                now + TimeDelta::days(MAX_REMINDER_HORIZON_DAYS + 1),
                "cli",
                None,
                None,
                now
            ),
            Err(AgencyError::InvalidInput(_))
        ));
    }
}
