//! Actions and their execution boundaries.
//!
//! An action is either a typed delivery ([`DeliverAction`]) or a bounded
//! agent run ([`AgentRunner`]). The engine only executes via these traits, so
//! tests can assert exactly what was delivered.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mimir_memory::{Evidence, MentalModel};
use serde::{Deserialize, Serialize};

use crate::context::ContextBlock;
use crate::error::AgencyError;
use crate::trigger::Trigger;

/// What happens after the user approves a suggestion (or when a `notify`-mode
/// rule fires): a concrete, fully rendered delivery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeliverAction {
    /// Deliver a desktop notification.
    Notify {
        /// Notification title.
        title: String,
        /// Notification body.
        body: String,
    },
    /// Write an `.eml` draft file to the drafts directory.
    EmailDraft {
        /// Optional recipient written as the `To` header.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        /// Email subject (the draft title).
        subject: String,
        /// Email body (the draft body).
        body: String,
    },
    /// Create a calendar event: recorded in Mimir's own calendar (the ledger)
    /// and, when `[actions.calendar]` is configured, written to the external
    /// CalDAV calendar too.
    CalendarEvent {
        /// Event title.
        title: String,
        /// Event start (UTC).
        starts_at: DateTime<Utc>,
        /// Event end (UTC).
        ends_at: DateTime<Utc>,
        /// Event description.
        description: String,
        /// Event location, if given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
    },
    /// Call a Home Assistant service.
    HomeAssistant {
        /// Service name `domain.service`.
        service: String,
        /// JSON service data (templates already rendered).
        data: serde_json::Value,
    },
    /// Forget (delete) a Hindsight memory document. Only executed when the
    /// user approves the curation proposal in the inbox.
    MemoryForget {
        /// The document id to delete.
        document_id: String,
        /// Why the memory should be forgotten (shown in the inbox).
        reason: String,
    },
    /// Create an internal reminder. Produced by the agent's `create_reminder`
    /// tool during a rule run and routed through that rule's policy (created
    /// automatically for `autonomous` rules, queued in the inbox for
    /// `managed` rules).
    CreateReminder {
        /// Reminder title.
        title: String,
        /// When it is due (UTC).
        due_at: DateTime<Utc>,
        /// Optional notes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notes: Option<String>,
        /// Optional Hindsight document the reminder came from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_document: Option<String>,
        /// Provenance label (e.g. `rule:flight.prep`).
        source: String,
    },
}

impl DeliverAction {
    /// Short label for the delivery target.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Notify { .. } => "notify",
            Self::EmailDraft { .. } => "email_draft",
            Self::CalendarEvent { .. } => "calendar_event",
            Self::HomeAssistant { .. } => "home_assistant",
            Self::MemoryForget { .. } => "memory_forget",
            Self::CreateReminder { .. } => "create_reminder",
        }
    }

    /// Whether the delivery changes something outside Mimir and therefore
    /// requires the user's approval in an `autonomous` rule unless autonomous
    /// side effects are explicitly enabled.
    ///
    /// Notifications, email draft files and internal reminders are safe;
    /// Home Assistant service calls, CalDAV event creation and memory
    /// deletion are consequential.
    pub fn is_consequential(&self) -> bool {
        match self {
            Self::Notify { .. } | Self::EmailDraft { .. } | Self::CreateReminder { .. } => false,
            Self::CalendarEvent { .. } | Self::HomeAssistant { .. } | Self::MemoryForget { .. } => {
                true
            }
        }
    }

    /// Whether the approval feedback loop should retain a feedback document
    /// for this action. Memory curation is bookkeeping, not a suggestion the
    /// preference model should learn from, so it is skipped.
    pub fn retains_feedback_document(&self) -> bool {
        !matches!(self, Self::MemoryForget { .. })
    }
}

/// Executes a concrete delivery action.
#[async_trait]
pub trait Deliverer: Send + Sync {
    /// Deliver the action, returning an error if the transport failed.
    async fn deliver(&self, action: &DeliverAction) -> Result<(), AgencyError>;
}

/// A deliverer that supports only desktop notifications, wrapping a
/// [`Notifier`]. Used where no outbound integrations are configured (and in
/// tests that assert on notifications).
pub struct NotifyOnly(pub Arc<dyn Notifier>);

#[async_trait]
impl Deliverer for NotifyOnly {
    async fn deliver(&self, action: &DeliverAction) -> Result<(), AgencyError> {
        match action {
            DeliverAction::Notify { title, body } => self.0.notify(title, body).await,
            other => Err(AgencyError::Notify(format!(
                "delivery action `{}` is not supported by this Mimir (only notify is configured)",
                other.kind()
            ))),
        }
    }
}

/// A deliverer that records every action in memory (tests and dry runs).
#[derive(Debug, Default)]
pub struct RecordingDeliverer {
    actions: std::sync::Mutex<Vec<DeliverAction>>,
}

impl RecordingDeliverer {
    /// Create an empty recording deliverer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Actions delivered so far.
    pub fn actions(&self) -> Vec<DeliverAction> {
        self.actions
            .lock()
            .expect("recording deliverer lock poisoned")
            .clone()
    }
}

#[async_trait]
impl Deliverer for RecordingDeliverer {
    async fn deliver(&self, action: &DeliverAction) -> Result<(), AgencyError> {
        self.actions
            .lock()
            .expect("recording deliverer lock poisoned")
            .push(action.clone());
        Ok(())
    }
}

/// Delivers a notification to the user.
#[async_trait]
pub trait Notifier: Send + Sync {
    /// Deliver a notification.
    async fn notify(&self, title: &str, body: &str) -> Result<(), AgencyError>;
}

/// The system notifier: a macOS Notification Centre alert via `osascript`,
/// falling back to a tracing event on other platforms.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemNotifier;

#[async_trait]
impl Notifier for SystemNotifier {
    async fn notify(&self, title: &str, body: &str) -> Result<(), AgencyError> {
        #[cfg(target_os = "macos")]
        {
            let script = format!(
                "display notification \"{}\" with title \"{}\"",
                escape_applescript(body),
                escape_applescript(title)
            );
            let status = tokio::process::Command::new("osascript")
                .arg("-e")
                .arg(&script)
                .status()
                .await
                .map_err(|e| AgencyError::Notify(format!("osascript failed: {e}")))?;
            if !status.success() {
                return Err(AgencyError::Notify(format!(
                    "osascript exited with {status}"
                )));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            tracing::info!(title = %title, body = %body, "notification");
            Ok(())
        }
    }
}

/// A notifier that only logs (headless machines, tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct LogNotifier;

#[async_trait]
impl Notifier for LogNotifier {
    async fn notify(&self, title: &str, body: &str) -> Result<(), AgencyError> {
        tracing::info!(title = %title, body = %body, "notification");
        Ok(())
    }
}

/// Escape a string for embedding in an AppleScript string literal.
pub fn escape_applescript(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
        .chars()
        .take(600)
        .collect()
}

/// A request to the bounded agent harness.
#[derive(Debug, Clone)]
pub struct AgentRunRequest {
    /// The rule that triggered the run.
    pub rule_name: String,
    /// The rendered goal for the agent.
    pub goal: String,
    /// The trigger that caused the run.
    pub trigger: Trigger,
    /// Evidence gathered from memory.
    pub evidence: Vec<Evidence>,
    /// The preference mental model, if the rule requested one.
    pub mental_model: Option<MentalModel>,
    /// Deterministic context packs gathered in Rust for this run.
    pub context: Vec<ContextBlock>,
    /// Tool names the run may use.
    pub tools: Vec<String>,
    /// Round budget override.
    pub max_turns: Option<u8>,
    /// Wall-clock budget override.
    pub max_seconds: Option<u64>,
}

/// The result of a bounded agent run.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRunOutput {
    /// The final answer text.
    pub text: String,
    /// Number of tool calls made.
    pub tool_calls: usize,
    /// Typed proposals produced by side-effecting tools during the run
    /// (e.g. `create_reminder`). The engine routes them through the rule's
    /// policy: safe outcomes apply automatically for `autonomous` rules and
    /// queue in the inbox for approval otherwise.
    pub proposals: Vec<DeliverAction>,
}

/// Runs a bounded agent.
#[async_trait]
pub trait AgentRunner: Send + Sync {
    /// Run the agent on a request.
    async fn run(&self, request: AgentRunRequest) -> Result<AgentRunOutput, AgencyError>;
}

/// A notifier that records notifications in memory instead of delivering
/// them (useful in tests and dry runs).
#[derive(Debug, Default)]
pub struct RecordingNotifier {
    sent: std::sync::Mutex<Vec<(String, String)>>,
}

impl RecordingNotifier {
    /// Create an empty recording notifier.
    pub fn new() -> Self {
        Self::default()
    }

    /// Notifications delivered so far.
    pub fn sent(&self) -> Vec<(String, String)> {
        self.sent
            .lock()
            .expect("recording notifier lock poisoned")
            .clone()
    }
}

#[async_trait]
impl Notifier for RecordingNotifier {
    async fn notify(&self, title: &str, body: &str) -> Result<(), AgencyError> {
        self.sent
            .lock()
            .expect("recording notifier lock poisoned")
            .push((title.to_string(), body.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applescript_escaping_quotes_and_backslashes() {
        assert_eq!(escape_applescript("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(escape_applescript("a\\b"), "a\\\\b");
        assert_eq!(escape_applescript("line1\nline2"), "line1 line2");
    }

    #[test]
    fn applescript_escaping_truncates() {
        let long: String = "a".repeat(1000);
        assert_eq!(escape_applescript(&long).chars().count(), 600);
    }

    #[tokio::test]
    async fn recording_notifier_records() {
        let notifier = RecordingNotifier::new();
        notifier.notify("Title", "Body").await.unwrap();
        assert_eq!(
            notifier.sent(),
            vec![("Title".to_string(), "Body".to_string())]
        );
    }
}
