//! Actions and their execution boundaries.
//!
//! An action is either a typed delivery ([`DeliverAction`]) or a bounded
//! agent run ([`AgentRunner`]). The engine only executes via these traits, so
//! tests can assert exactly what was delivered.

use async_trait::async_trait;
use mimir_memory::{Evidence, MentalModel};
use serde::{Deserialize, Serialize};

use crate::error::AgencyError;
use crate::trigger::Trigger;

/// What happens after the user approves a suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeliverAction {
    /// Deliver a desktop notification.
    Notify {
        /// Notification title.
        title: String,
        /// Notification body.
        body: String,
    },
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
    /// Tool names the run may use.
    pub tools: Vec<String>,
    /// Round budget override.
    pub max_turns: Option<u8>,
    /// Wall-clock budget override.
    pub max_seconds: Option<u64>,
}

/// The result of a bounded agent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunOutput {
    /// The final answer text.
    pub text: String,
    /// Number of tool calls made.
    pub tool_calls: usize,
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
