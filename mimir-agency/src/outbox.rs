//! Delivery outbox: persisted delivery attempts with exponential backoff.
//!
//! Every attempt to deliver a [`crate::actions::DeliverAction`] — an
//! autonomous notification/email/Home Assistant call or a user-approved
//! suggestion — is recorded in the ledger's `outbox` table before the
//! transport is called. A failed attempt is retried by the daemon scheduler
//! with exponential backoff (60 s, 2 min, 4 min, 8 min) up to
//! [`OUTBOX_MAX_ATTEMPTS`]; approval-linked deliveries become `executed` when
//! a retry succeeds, and failed approvals can be retried immediately with
//! `mimir retry <approval-id>`.
//!
//! Retries are at-least-once: a transport that failed after the remote side
//! accepted the action (a lost response) may be applied twice.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::actions::DeliverAction;

/// Deliveries are attempted at most this many times before giving up.
pub const OUTBOX_MAX_ATTEMPTS: u32 = 5;
/// Delay before the first retry after a failed attempt (60 seconds).
pub const OUTBOX_BASE_BACKOFF_SECS: i64 = 60;
/// Cap on the exponential retry delay (1 hour).
pub const OUTBOX_MAX_BACKOFF_SECS: i64 = 3600;
/// Maximum outbox entries attempted in one daemon scheduler tick.
pub const MAX_OUTBOX_PER_TICK: u32 = 20;
/// Maximum stored error-message length (characters).
pub const MAX_OUTBOX_ERROR_CHARS: usize = 500;

/// Lifecycle of an outbox delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    /// Delivered or waiting for its next retry.
    Pending,
    /// Delivered successfully.
    Delivered,
    /// Gave up after [`OUTBOX_MAX_ATTEMPTS`] failed attempts.
    Failed,
}

impl OutboxStatus {
    /// Wire value stored in SQLite and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }

    /// Parse a stored wire value.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "delivered" => Some(Self::Delivered),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One persisted delivery attempt queue item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboxEntry {
    /// Outbox id (UUID).
    pub id: String,
    /// The approval this delivery belongs to, when the user approved it.
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Rule that produced the delivery.
    pub rule_name: String,
    /// Trigger that caused it.
    pub trigger_id: String,
    /// Notification/draft title.
    pub title: String,
    /// Notification/draft body.
    pub body: String,
    /// The concrete action being delivered.
    pub deliver: DeliverAction,
    /// Current status.
    pub status: OutboxStatus,
    /// Attempts made so far.
    pub attempts: u32,
    /// When the next retry is due (or when the first attempt was due).
    pub next_attempt_at: DateTime<Utc>,
    /// Last delivery error, if an attempt failed.
    #[serde(default)]
    pub last_error: Option<String>,
    /// When the entry was created.
    pub created_at: DateTime<Utc>,
    /// When the entry last changed.
    pub updated_at: DateTime<Utc>,
}

impl OutboxEntry {
    /// Build a pending outbox entry, due immediately.
    pub fn new(
        approval_id: Option<&str>,
        rule_name: &str,
        trigger_id: &str,
        title: &str,
        body: &str,
        deliver: &DeliverAction,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            approval_id: approval_id.map(str::to_string),
            rule_name: rule_name.to_string(),
            trigger_id: trigger_id.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            deliver: deliver.clone(),
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: now,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Whether the entry is still waiting for delivery or retry.
    pub fn is_pending(&self) -> bool {
        self.status == OutboxStatus::Pending
    }
}

/// The result of one delivery attempt through the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxAttempt {
    /// The transport accepted the action.
    Delivered,
    /// The transport failed; `retry_scheduled_for` is `None` when the attempt
    /// budget is exhausted.
    Failed {
        /// The transport error message.
        error: String,
        /// When the next automatic retry is due, if any.
        retry_scheduled_for: Option<DateTime<Utc>>,
    },
}

/// Summary of one daemon outbox retry pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutboxReport {
    /// Entries attempted.
    pub attempted: u32,
    /// Entries delivered on this pass.
    pub delivered: u32,
    /// Entries whose attempt failed on this pass.
    pub failed: u32,
}

/// Backoff after the `attempts`-th failed attempt (1-based): 60 s, 2 min,
/// 4 min, 8 min, … capped at [`OUTBOX_MAX_BACKOFF_SECS`].
pub fn backoff(attempts: u32) -> chrono::Duration {
    let shift = attempts.saturating_sub(1).min(16);
    let secs = OUTBOX_BASE_BACKOFF_SECS
        .saturating_mul(1_i64 << shift)
        .min(OUTBOX_MAX_BACKOFF_SECS);
    chrono::Duration::seconds(secs)
}

/// Bound a stored error message.
pub fn truncate_error(raw: &str) -> String {
    raw.chars().take(MAX_OUTBOX_ERROR_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips() {
        for status in [
            OutboxStatus::Pending,
            OutboxStatus::Delivered,
            OutboxStatus::Failed,
        ] {
            assert_eq!(OutboxStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(OutboxStatus::parse("bogus"), None);
    }

    #[test]
    fn backoff_doubles_and_caps_at_an_hour() {
        assert_eq!(backoff(0), chrono::Duration::seconds(60));
        assert_eq!(backoff(1), chrono::Duration::seconds(60));
        assert_eq!(backoff(2), chrono::Duration::seconds(120));
        assert_eq!(backoff(3), chrono::Duration::seconds(240));
        assert_eq!(backoff(4), chrono::Duration::seconds(480));
        assert_eq!(backoff(5), chrono::Duration::seconds(960));
        assert_eq!(backoff(10), chrono::Duration::seconds(3600));
        assert_eq!(backoff(u32::MAX), chrono::Duration::seconds(3600));
    }

    #[test]
    fn error_truncation_is_character_safe() {
        let long = "é".repeat(MAX_OUTBOX_ERROR_CHARS + 20);
        let truncated = truncate_error(&long);
        assert_eq!(truncated.chars().count(), MAX_OUTBOX_ERROR_CHARS);
        assert_eq!(truncate_error("short"), "short");
    }

    #[test]
    fn new_entry_is_pending_and_due_now() {
        let now = DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let action = DeliverAction::Notify {
            title: "T".into(),
            body: "B".into(),
        };
        let entry = OutboxEntry::new(None, "rule", "trigger", "T", "B", &action, now);
        assert!(entry.is_pending());
        assert_eq!(entry.attempts, 0);
        assert_eq!(entry.next_attempt_at, now);
        assert!(entry.approval_id.is_none());
    }
}
