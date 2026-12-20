//! Deterministic opportunity scoring.
//!
//! The score is a plain number in `0.0..=1.0` combined from urgency, the
//! amount of evidence recall found, and whether a preference mental model was
//! available. It is explainable and testable: no LLM touches it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::trigger::{Trigger, TriggerPayload};

/// A computed opportunity score with its components.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    /// Final score in `0.0..=1.0`.
    pub total: f64,
    /// Urgency component in `0.0..=1.0`.
    pub urgency: f64,
    /// Evidence component in `0.0..=1.0`.
    pub evidence: f64,
    /// Whether a preference mental model was available.
    pub has_mental_model: bool,
}

/// Time-to-start urgency for an upcoming event.
///
/// ≤2h → 1.0, ≤6h → 0.8, ≤24h → 0.5, ≤72h → 0.2, otherwise 0.1.
pub fn urgency(trigger: &Trigger, now: DateTime<Utc>) -> f64 {
    match &trigger.payload {
        TriggerPayload::EventUpcoming(event) => {
            let seconds = (event.starts_at - now).num_seconds();
            if seconds <= 2 * 3600 {
                1.0
            } else if seconds <= 6 * 3600 {
                0.8
            } else if seconds <= 24 * 3600 {
                0.5
            } else if seconds <= 72 * 3600 {
                0.2
            } else {
                0.1
            }
        }
        TriggerPayload::MemoryChanged(_) => 0.3,
        // A timer slot is due by design; mid-band baseline so standing rules
        // pass modest score floors without outranking imminent events.
        TriggerPayload::Timer(_) => 0.5,
        // A reminder is due now: the most urgent thing Mimir can hold.
        TriggerPayload::ReminderDue(_) => 1.0,
        // Fresh mail deserves a look, below an imminent event or due reminder.
        TriggerPayload::EmailReceived(_) => 0.6,
    }
}

/// Compute the deterministic opportunity score.
pub fn score(
    trigger: &Trigger,
    now: DateTime<Utc>,
    evidence_count: usize,
    has_mental_model: bool,
) -> Score {
    let urgency = urgency(trigger, now);
    let evidence = (evidence_count as f64 / 5.0).clamp(0.0, 1.0);
    let total = (0.3 + 0.4 * urgency + 0.2 * evidence + if has_mental_model { 0.1 } else { 0.0 })
        .clamp(0.0, 1.0);
    Score {
        total,
        urgency,
        evidence,
        has_mental_model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger::{EventUpcoming, TriggerKind};
    use chrono::Utc;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn trigger_at(starts_at: &str) -> Trigger {
        Trigger::new(
            TriggerKind::Connector,
            "k",
            at("2026-12-19T12:00:00Z"),
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "e".into(),
                title: "Flight".into(),
                starts_at: at(starts_at),
                ends_at: None,
                location: None,
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: None,
            }),
        )
    }

    #[test]
    fn urgency_bands_are_monotonic() {
        let now = at("2026-12-19T12:00:00Z");
        let soon = trigger_at("2026-12-19T13:00:00Z");
        let six_hours = trigger_at("2026-12-19T17:30:00Z");
        let day = trigger_at("2026-12-20T08:00:00Z");
        let two_days = trigger_at("2026-12-21T12:00:00Z");
        let week = trigger_at("2026-12-25T12:00:00Z");
        assert_eq!(urgency(&soon, now), 1.0);
        assert_eq!(urgency(&six_hours, now), 0.8);
        assert_eq!(urgency(&day, now), 0.5);
        assert_eq!(urgency(&two_days, now), 0.2);
        assert_eq!(urgency(&week, now), 0.1);
    }

    #[test]
    fn evidence_and_mental_model_raise_the_total() {
        let now = at("2026-12-19T12:00:00Z");
        let t = trigger_at("2026-12-19T13:00:00Z");
        let none = score(&t, now, 0, false);
        let some = score(&t, now, 3, false);
        let full = score(&t, now, 5, true);
        assert!(none.total < some.total);
        assert!(some.total < full.total);
        assert!((full.total - 1.0).abs() < 1e-9);
        assert!(none.total >= 0.0 && none.total <= 1.0);
    }

    #[test]
    fn memory_change_has_a_low_baseline_urgency() {
        let now = at("2026-12-19T12:00:00Z");
        let t = Trigger::new(
            TriggerKind::Memory,
            "k",
            now,
            vec![],
            TriggerPayload::MemoryChanged(crate::trigger::MemoryChanged {
                event: "retain.completed".into(),
                bank_id: "devansh".into(),
                operation_id: None,
                status: None,
                document_id: None,
                tags: vec![],
                summary: None,
            }),
        );
        assert_eq!(urgency(&t, now), 0.3);
    }

    #[test]
    fn due_reminder_has_top_urgency() {
        let now = at("2026-12-19T12:00:00Z");
        let t = Trigger::new(
            TriggerKind::Reminder,
            "reminder.due:r1:1",
            now,
            vec![],
            TriggerPayload::ReminderDue(crate::trigger::ReminderDue {
                reminder_id: "r1".into(),
                title: "Check visa".into(),
                due_at: now,
                notes: None,
                source: "cli".into(),
                source_document: None,
                snooze_count: 0,
            }),
        );
        assert_eq!(urgency(&t, now), 1.0);
        assert!(score(&t, now, 0, false).total >= 0.7);
    }
}
