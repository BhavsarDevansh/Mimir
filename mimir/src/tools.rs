//! Binary-level typed tools backed by Mimir's own state (the ledger).

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use mimir_agency::reminder::MAX_REMINDER_HORIZON_DAYS;
use mimir_agency::{
    AgencyError, Approval, ApprovalStatus, DeliverAction, Ledger, Reminder, parse_duration,
};
use mimir_core::tools::builtins::TOOL_MEMORY_FORGET;
use mimir_core::tools::{Tool, ToolError};
use serde_json::{Value, json};
use uuid::Uuid;

/// Tool name: search Mimir's calendar ledger.
pub const TOOL_CALENDAR_SEARCH: &str = "calendar_search";
/// Tool name: schedule an internal Mimir reminder.
pub const TOOL_CREATE_REMINDER: &str = "create_reminder";
/// Tool name: search the local email archive.
pub const TOOL_EMAIL_SEARCH: &str = "email_search";

/// Maximum length of a forget-proposal document id or reason.
const MAX_FORGET_ID_CHARS: usize = 200;
const MAX_FORGET_REASON_CHARS: usize = 500;
/// Document-id prefixes the agent may not propose forgetting; Mimir manages
/// their lifecycle (calendar sync, feedback records).
const PROTECTED_FORGET_PREFIXES: [&str; 2] = ["mimir:feedback:", "mimir:calendar:"];

fn required_text<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::InvalidArgs(format!("missing required string `{key}`")))
}

/// Proposes forgetting a memory document: the request is queued in the user's
/// inbox as an approval, and nothing is deleted until the user approves it.
pub struct ProposeForgetTool {
    ledger: Ledger,
}

impl ProposeForgetTool {
    /// Build the tool over the ledger.
    pub fn new(ledger: Ledger) -> Self {
        Self { ledger }
    }
}

#[async_trait]
impl Tool for ProposeForgetTool {
    fn name(&self) -> &str {
        TOOL_MEMORY_FORGET
    }

    fn description(&self) -> &str {
        "Propose forgetting a memory document by its document id. The proposal waits in the user's inbox for approval; nothing is deleted until the user approves it. Use when the user asks to forget something or a stored fact is clearly wrong or obsolete."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "document_id": { "type": "string", "description": "The document id to forget, e.g. mimir:harness:abc or mimir:chat:session-1." },
                "reason": { "type": "string", "description": "Why this memory should be forgotten (shown to the user in the inbox)." }
            },
            "required": ["document_id", "reason"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let document_id = required_text(&args, "document_id")?;
        if document_id.chars().count() > MAX_FORGET_ID_CHARS
            || document_id
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(ToolError::InvalidArgs(format!(
                "`document_id` must be one id without whitespace (max {MAX_FORGET_ID_CHARS} characters)"
            )));
        }
        if PROTECTED_FORGET_PREFIXES
            .iter()
            .any(|prefix| document_id.starts_with(prefix))
        {
            return Err(ToolError::InvalidArgs(format!(
                "document `{document_id}` is managed by Mimir and cannot be forgotten by the agent"
            )));
        }
        let reason = required_text(&args, "reason")?;
        if reason.chars().count() > MAX_FORGET_REASON_CHARS || reason.chars().any(char::is_control)
        {
            return Err(ToolError::InvalidArgs(format!(
                "`reason` must be a single-text reason up to {MAX_FORGET_REASON_CHARS} characters"
            )));
        }
        let now = Utc::now();
        let approval = Approval {
            id: Uuid::new_v4().to_string(),
            decision_id: "memory-curation".into(),
            rule_name: "memory.curation".into(),
            trigger_id: "tool:memory_forget".into(),
            title: format!("Forget memory: {document_id}"),
            body: format!(
                "{reason}\n\nApproving deletes the Hindsight document {document_id} and everything derived from it."
            ),
            status: ApprovalStatus::Pending,
            deliver: DeliverAction::MemoryForget {
                document_id: document_id.to_string(),
                reason: reason.to_string(),
            },
            evidence: Vec::new(),
            created_at: now,
            decided_at: None,
        };
        self.ledger
            .create_approval(&approval)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(format!(
            "Forget proposal queued for approval (id: {}). Nothing has been deleted yet; the user can approve or reject it in `mimir inbox`.",
            approval.id
        ))
    }
}

/// Schedules an internal reminder in Mimir's ledger. The daemon's scheduler
/// emits a `reminder.due` trigger when it comes due.
pub struct CreateReminderTool {
    ledger: Ledger,
}

impl CreateReminderTool {
    /// Build the tool over the ledger.
    pub fn new(ledger: Ledger) -> Self {
        Self { ledger }
    }
}

const REMINDER_TOOL_DESCRIPTION: &str = "Create an internal reminder that Mimir will surface at the due time. Use it when the user asks to be reminded (e.g. 'remind me in 3 days') or when you spot a follow-up worth scheduling. Give either `due_at` (RFC 3339) or `in` (a duration from now such as '3d' or '2h 30m').";

fn reminder_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": { "type": "string", "description": "What to remind the user about (one short line)." },
            "due_at": { "type": "string", "description": "When the reminder is due, in RFC 3339 (UTC or with offset). Use either due_at or in." },
            "in": { "type": "string", "description": "Delay from now as a duration, e.g. '3d', '6h', '2h 30m'. Use either due_at or in." },
            "notes": { "type": "string", "description": "Optional extra details to include with the reminder." },
            "source_document": { "type": "string", "description": "Optional memory document id this reminder came from (provenance)." }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

struct ReminderFields {
    title: String,
    due_at: DateTime<Utc>,
    notes: Option<String>,
    source_document: Option<String>,
}

/// Parse and validate the `create_reminder` arguments (shared by the direct
/// chat tool and the proposal tool used inside rule runs).
fn parse_reminder_fields(args: &Value, now: DateTime<Utc>) -> Result<ReminderFields, ToolError> {
    let title = required_text(args, "title")?;
    let due_raw = args
        .get("due_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let in_raw = args
        .get("in")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let due_at = match (due_raw, in_raw) {
        (Some(_), Some(_)) => {
            return Err(ToolError::InvalidArgs(
                "provide either `due_at` or `in`, not both".into(),
            ));
        }
        (None, None) => {
            return Err(ToolError::InvalidArgs(
                "provide `due_at` (RFC 3339) or `in` (a duration such as \"3d\")".into(),
            ));
        }
        (Some(raw), None) => DateTime::parse_from_rfc3339(raw)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|e| ToolError::InvalidArgs(format!("invalid `due_at`: {e}")))?,
        (None, Some(raw)) => {
            let duration = parse_duration(raw)
                .map_err(|e| ToolError::InvalidArgs(format!("invalid `in`: {e}")))?;
            if duration.is_zero() {
                return Err(ToolError::InvalidArgs(
                    "`in` must be a positive duration".into(),
                ));
            }
            let delta = TimeDelta::from_std(duration)
                .map_err(|e| ToolError::InvalidArgs(format!("invalid `in`: {e}")))?;
            if delta > TimeDelta::days(MAX_REMINDER_HORIZON_DAYS) {
                return Err(ToolError::InvalidArgs(
                    "`in` is more than five years ahead".into(),
                ));
            }
            now + delta
        }
    };
    let notes = args.get("notes").and_then(Value::as_str);
    let source_document = args.get("source_document").and_then(Value::as_str);
    let validated =
        Reminder::new(title, due_at, "tool", notes, source_document, now).map_err(|e| match e {
            AgencyError::InvalidInput(message) => ToolError::InvalidArgs(message),
            other => ToolError::Failed(other.to_string()),
        })?;
    Ok(ReminderFields {
        title: validated.title,
        due_at: validated.due_at,
        notes: validated.notes,
        source_document: validated.source_document,
    })
}

#[async_trait]
impl Tool for CreateReminderTool {
    fn name(&self) -> &str {
        TOOL_CREATE_REMINDER
    }

    fn description(&self) -> &str {
        REMINDER_TOOL_DESCRIPTION
    }

    fn parameters(&self) -> Value {
        reminder_parameters()
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let now = Utc::now();
        let fields = parse_reminder_fields(&args, now)?;
        let reminder = Reminder::new(
            &fields.title,
            fields.due_at,
            "tool",
            fields.notes.as_deref(),
            fields.source_document.as_deref(),
            now,
        )
        .map_err(|e| ToolError::Failed(e.to_string()))?;
        self.ledger
            .create_reminder(&reminder)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(format!(
            "Reminder {} created: \"{}\" due {}.",
            reminder.id,
            reminder.title,
            reminder.due_at.to_rfc3339()
        ))
    }
}

/// Records `create_reminder` calls as typed proposals instead of creating
/// reminders directly. Used inside rule agent runs so the engine can route the
/// proposals through the rule's policy (auto-apply for `autonomous` rules, the
/// inbox for `managed` rules).
pub struct ProposedCreateReminderTool {
    proposals: std::sync::Arc<std::sync::Mutex<Vec<DeliverAction>>>,
    rule_name: String,
}

impl ProposedCreateReminderTool {
    /// Build the proposal tool over a shared proposal buffer for `rule_name`.
    pub fn new(
        proposals: std::sync::Arc<std::sync::Mutex<Vec<DeliverAction>>>,
        rule_name: impl Into<String>,
    ) -> Self {
        Self {
            proposals,
            rule_name: rule_name.into(),
        }
    }
}

#[async_trait]
impl Tool for ProposedCreateReminderTool {
    fn name(&self) -> &str {
        TOOL_CREATE_REMINDER
    }

    fn description(&self) -> &str {
        REMINDER_TOOL_DESCRIPTION
    }

    fn parameters(&self) -> Value {
        reminder_parameters()
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let now = Utc::now();
        let fields = parse_reminder_fields(&args, now)?;
        let source = format!("rule:{}", self.rule_name);
        let reminder = Reminder::new(
            &fields.title,
            fields.due_at,
            &source,
            fields.notes.as_deref(),
            fields.source_document.as_deref(),
            now,
        )
        .map_err(|e| match e {
            AgencyError::InvalidInput(message) => ToolError::InvalidArgs(message),
            other => ToolError::Failed(other.to_string()),
        })?;
        self.proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(DeliverAction::CreateReminder {
                title: reminder.title.clone(),
                due_at: reminder.due_at,
                notes: reminder.notes.clone(),
                source_document: reminder.source_document.clone(),
                source,
            });
        Ok(format!(
            "Reminder proposal recorded: \"{}\" due {}. It will be created according to this rule's policy (automatically for an autonomous rule, or after the user approves it for a managed rule).",
            reminder.title,
            reminder.due_at.to_rfc3339()
        ))
    }
}

/// Searches received mail in the local Apple Mail store by text, sender,
/// subject, and date. Deep dives only: results are bounded and nothing is
/// ingested into the ledger or Hindsight by a search.
pub struct EmailSearchTool {
    mail_root: Option<PathBuf>,
}

impl EmailSearchTool {
    /// Build the tool for a resolved mail-store root (`None` disables it).
    pub fn new(mail_root: Option<PathBuf>) -> Self {
        Self { mail_root }
    }
}

#[async_trait]
impl Tool for EmailSearchTool {
    fn name(&self) -> &str {
        TOOL_EMAIL_SEARCH
    }

    fn description(&self) -> &str {
        "Search the user's local email archive (Apple Mail) for received messages by words, sender, subject, or date. Returns compact matches with dates, senders, subjects, and snippets. Use for deep dives such as checking whether an email confirms a visa, booking, or order."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Words to find in the subject, sender, or body (all words must match, case-insensitive)." },
                "from": { "type": "string", "description": "Only mail whose sender name or address contains this text." },
                "subject": { "type": "string", "description": "Only mail whose subject contains this text." },
                "since": { "type": "string", "description": "Only mail received on or after this RFC 3339 time." },
                "until": { "type": "string", "description": "Only mail received on or before this RFC 3339 time." },
                "limit": { "type": "integer", "description": "Maximum matches to return (1-20, default 10)." }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let Some(root) = self.mail_root.clone() else {
            return Err(ToolError::Failed(
                "email sense is not configured: set [email] mail_root in the config".into(),
            ));
        };
        let optional = |key: &str| -> Option<String> {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let parse_time = |key: &str| -> Result<Option<DateTime<Utc>>, ToolError> {
            let Some(raw) = optional(key) else {
                return Ok(None);
            };
            DateTime::parse_from_rfc3339(&raw)
                .map(|value| Some(value.with_timezone(&Utc)))
                .map_err(|e| ToolError::InvalidArgs(format!("invalid `{key}`: {e}")))
        };
        let query = optional("query");
        let from = optional("from");
        let subject = optional("subject");
        let since = parse_time("since")?;
        let until = parse_time("until")?;
        if let (Some(since), Some(until)) = (since, until)
            && until < since
        {
            return Err(ToolError::InvalidArgs(
                "`until` must not be before `since`".into(),
            ));
        }
        if query.is_none()
            && from.is_none()
            && subject.is_none()
            && since.is_none()
            && until.is_none()
        {
            return Err(ToolError::InvalidArgs(
                "provide at least one of `query`, `from`, `subject`, `since`, `until`".into(),
            ));
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 20) as usize)
            .unwrap_or(10);
        let search = crate::mail_source::MailSearchQuery {
            query,
            from,
            subject,
            since,
            until,
            limit,
        };
        let hits = tokio::task::spawn_blocking(move || {
            crate::mail_source::search_mail_store(&root, &search)
        })
        .await
        .map_err(|e| ToolError::Failed(format!("email search task failed: {e}")))?;
        if hits.is_empty() {
            return Ok("No matching emails.".to_string());
        }
        let mut out = format!("{} matching email(s), newest first:", hits.len());
        for hit in hits {
            out.push_str(&format!(
                "\n- {} {} | {} | {} | mailbox: {} | id: {}\n  {}",
                hit.received_at.format("%Y-%m-%d"),
                hit.received_at.format("%H:%M UTC"),
                hit.from,
                hit.subject,
                hit.folder,
                hit.email_id,
                hit.snippet
            ));
        }
        Ok(out.chars().take(6000).collect())
    }
}

/// Searches events stored in Mimir's calendar ledger (including expanded
/// recurring occurrences) by time window and optional text.
pub struct CalendarSearchTool {
    ledger: Ledger,
}

impl CalendarSearchTool {
    /// Build the tool over the ledger.
    pub fn new(ledger: Ledger) -> Self {
        Self { ledger }
    }
}

#[async_trait]
impl Tool for CalendarSearchTool {
    fn name(&self) -> &str {
        TOOL_CALENDAR_SEARCH
    }

    fn description(&self) -> &str {
        "Search the user's calendar for events in a time window (UTC), optionally filtered by text. Returns compact event lines with ids."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "from": { "type": "string", "description": "Window start in RFC 3339 UTC (default: now minus 1 day)." },
                "to": { "type": "string", "description": "Window end in RFC 3339 UTC (default: now plus 7 days)." },
                "query": { "type": "string", "description": "Optional case-insensitive text filter on title, location and description." },
                "limit": { "type": "integer", "description": "Maximum events to return (1-50, default 20)." }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let now = Utc::now();
        let parse_time = |key: &str| -> Result<Option<DateTime<Utc>>, ToolError> {
            let Some(raw) = args
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Ok(None);
            };
            DateTime::parse_from_rfc3339(raw)
                .map(|value| Some(value.with_timezone(&Utc)))
                .map_err(|e| ToolError::InvalidArgs(format!("invalid `{key}`: {e}")))
        };
        let from = parse_time("from")?.unwrap_or_else(|| now - chrono::Duration::days(1));
        let to = parse_time("to")?.unwrap_or_else(|| now + chrono::Duration::days(7));
        if to <= from {
            return Err(ToolError::InvalidArgs("`to` must be after `from`".into()));
        }
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 50) as usize)
            .unwrap_or(20);

        let events = self
            .ledger
            .occurrences_between(from, to)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let matched: Vec<_> = events
            .into_iter()
            .filter(|event| match &query {
                None => true,
                Some(query) => {
                    event.title.to_lowercase().contains(query)
                        || event
                            .location
                            .as_deref()
                            .is_some_and(|loc| loc.to_lowercase().contains(query))
                        || event
                            .description
                            .as_deref()
                            .is_some_and(|desc| desc.to_lowercase().contains(query))
                }
            })
            .take(limit)
            .collect();
        if matched.is_empty() {
            return Ok("No matching calendar events.".to_string());
        }
        let mut out = format!(
            "{} calendar event(s) from {} to {} (UTC):",
            matched.len(),
            from.to_rfc3339(),
            to.to_rfc3339()
        );
        for event in matched {
            let end = event
                .ends_at
                .map(|end| format!("–{}", end.format("%H:%M")))
                .unwrap_or_default();
            let location = event
                .location
                .map(|loc| format!(" at {loc}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "\n- {} {}{} {}{} [{}] (id: {})",
                event.starts_at.format("%Y-%m-%d"),
                event.starts_at.format("%H:%M"),
                end,
                event.title,
                location,
                event.event_kind.as_str(),
                event.id
            ));
        }
        Ok(out.chars().take(6000).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_agency::{CalendarEvent, EventKind};

    fn event(uid: &str, title: &str, starts: &str, location: Option<&str>) -> CalendarEvent {
        CalendarEvent {
            id: format!("calendar:default:{uid}"),
            account: "default".into(),
            source: "calendar:default".into(),
            key: uid.into(),
            href: None,
            uid: Some(uid.into()),
            title: title.into(),
            starts_at: DateTime::parse_from_rfc3339(starts)
                .unwrap()
                .with_timezone(&Utc),
            ends_at: None,
            location: location.map(str::to_string),
            description: None,
            status: None,
            recurrence_rule: None,
            timezone: None,
            exdates: vec![],
            overrides: vec![],
            attendees: vec![],
            organizer: None,
            event_kind: EventKind::Appointment,
            document_id: format!("mimir:calendar:default:{uid}"),
        }
    }

    #[tokio::test]
    async fn propose_forget_queues_an_approval_instead_of_deleting() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let tool = ProposeForgetTool::new(ledger.clone());
        let out = tool
            .call(json!({
                "document_id": "mimir:harness:old-fact",
                "reason": "The user said this is no longer true"
            }))
            .await
            .unwrap();
        assert!(out.contains("queued for approval"), "{out}");
        let pending = ledger.pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 1);
        let approval = &pending[0];
        assert_eq!(approval.rule_name, "memory.curation");
        assert_eq!(approval.title, "Forget memory: mimir:harness:old-fact");
        assert!(
            approval.body.contains("no longer true"),
            "{}",
            approval.body
        );
        assert_eq!(
            approval.deliver,
            DeliverAction::MemoryForget {
                document_id: "mimir:harness:old-fact".into(),
                reason: "The user said this is no longer true".into(),
            }
        );
        assert!(approval.deliver.is_consequential());
        assert!(!approval.deliver.retains_feedback_document());
        assert!(approval.deliver.kind() == "memory_forget");
    }

    #[tokio::test]
    async fn propose_forget_validates_inputs_and_protects_managed_documents() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let tool = ProposeForgetTool::new(ledger.clone());
        for bad in [
            json!({"reason": "x"}),
            json!({"document_id": "mimir:harness:a", "reason": "  "}),
            json!({"document_id": "mimir:harness:a b", "reason": "why"}),
            json!({"document_id": "mimir:feedback:approval-1", "reason": "why"}),
            json!({"document_id": "mimir:calendar:default:uid-1", "reason": "why"}),
            json!({"document_id": "mimir:harness:a", "reason": "line\nbreak"}),
            json!({"document_id": "mimir:harness:a", "reason": "r".repeat(501)}),
        ] {
            let err = tool.call(bad.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{bad} should be invalid args, got {err:?}"
            );
        }
        assert!(ledger.pending_approvals().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_reminder_stores_a_relative_reminder() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let tool = CreateReminderTool::new(ledger.clone());
        let out = tool
            .call(json!({"title": "Check visa", "in": "3d", "notes": "For the trip"}))
            .await
            .unwrap();
        assert!(out.contains("Check visa"), "{out}");
        let reminders = ledger.reminders(false, 10).await.unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0].title, "Check visa");
        assert_eq!(reminders[0].source, "tool");
        assert_eq!(reminders[0].notes.as_deref(), Some("For the trip"));
        let expected = Utc::now() + TimeDelta::days(3);
        assert!((reminders[0].due_at - expected).num_seconds().abs() < 30);
    }

    #[tokio::test]
    async fn create_reminder_accepts_absolute_time_and_rejects_bad_args() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let tool = CreateReminderTool::new(ledger.clone());
        let due = (Utc::now() + TimeDelta::hours(2)).to_rfc3339();
        let out = tool
            .call(json!({"title": "Call Sam", "due_at": due, "source_document": "mimir:email:1"}))
            .await
            .unwrap();
        assert!(out.contains("Call Sam"), "{out}");
        let reminders = ledger.reminders(false, 10).await.unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(
            reminders[0].source_document.as_deref(),
            Some("mimir:email:1")
        );

        for bad in [
            json!({"in": "1h"}),
            json!({"title": "x"}),
            json!({"title": "x", "in": "1h", "due_at": due}),
            json!({"title": "x", "in": "0s"}),
            json!({"title": "x", "due_at": "not-a-time"}),
            json!({"title": "x", "due_at": "2020-01-01T00:00:00Z"}),
        ] {
            let err = tool.call(bad.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{bad} should be invalid args, got {err:?}"
            );
        }
        assert_eq!(ledger.reminders(true, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn calendar_search_filters_by_window_and_text() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = Utc::now();
        for (uid, title, offset, location) in [
            ("a", "Dentist", 1, Some("Main Street")),
            ("b", "Flight NZ123", 2, Some("Auckland Airport")),
            ("c", "Far away", 30, None),
        ] {
            let starts = (now + chrono::Duration::days(offset)).to_rfc3339();
            ledger
                .upsert_event(&event(uid, title, &starts, location), now)
                .await
                .unwrap();
        }
        let tool = CalendarSearchTool::new(ledger);
        let out = tool.call(json!({})).await.unwrap();
        assert!(out.contains("Dentist"), "{out}");
        assert!(out.contains("Flight NZ123"), "{out}");
        assert!(!out.contains("Far away"), "outside default window: {out}");

        let filtered = tool.call(json!({"query": "airport"})).await.unwrap();
        assert!(filtered.contains("Flight NZ123"), "{filtered}");
        assert!(!filtered.contains("Dentist"), "{filtered}");

        let err = tool
            .call(json!({"from": "2026-12-20T00:00:00Z", "to": "2026-12-19T00:00:00Z"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    fn write_fixture_emlx(path: &std::path::Path, from: &str, subject: &str, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let raw = format!(
            "From: {from}\r\nSubject: {subject}\r\nDate: {}\r\nMessage-Id: <{}@example.com>\r\n\r\n{body}\r\n",
            Utc::now().to_rfc2822(),
            subject.replace(' ', "-")
        );
        std::fs::write(path, format!("{}\n{}", raw.len(), raw)).unwrap();
    }

    #[tokio::test]
    async fn email_search_tool_requires_configuration_and_valid_arguments() {
        let unconfigured = EmailSearchTool::new(None);
        let err = unconfigured
            .call(json!({"query": "visa"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err:?}");
        assert!(err.to_string().contains("mail_root"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let tool = EmailSearchTool::new(Some(dir.path().to_path_buf()));
        let err = tool.call(json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = tool
            .call(json!({"since": "2026-12-20T00:00:00Z", "until": "2026-12-19T00:00:00Z"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn email_search_tool_finds_mail_in_the_local_store() {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("V10").join("11111111-AAAA");
        std::fs::create_dir_all(account.join("Sync Issues.mbox")).unwrap();
        write_fixture_emlx(
            &account.join("Inbox.mbox/abc/Data/Messages/1.emlx"),
            "Visa Office <visa@example.gov>",
            "Your visa application",
            "Your visa has been approved.",
        );
        write_fixture_emlx(
            &account.join("Archive.mbox/abc/Data/Messages/2.emlx"),
            "Shop <shop@example.com>",
            "Order shipped",
            "Your parcel is on its way.",
        );
        write_fixture_emlx(
            &account.join("Sent Items.mbox/abc/Data/Messages/3.emlx"),
            "Me <me@example.com>",
            "Visa question",
            "Did my visa arrive?",
        );
        let tool = EmailSearchTool::new(Some(dir.path().to_path_buf()));
        let out = tool.call(json!({"query": "visa"})).await.unwrap();
        assert!(out.contains("Your visa application"), "{out}");
        assert!(out.contains("visa@example.gov"), "{out}");
        assert!(out.contains("mailbox: Inbox"), "{out}");
        assert!(!out.contains("Visa question"), "sent mail excluded: {out}");

        let by_subject = tool.call(json!({"subject": "ORDER"})).await.unwrap();
        assert!(by_subject.contains("Order shipped"), "{by_subject}");
        assert!(by_subject.contains("mailbox: Archive"), "{by_subject}");

        let none = tool.call(json!({"query": "zebra"})).await.unwrap();
        assert_eq!(none, "No matching emails.");
    }

    #[tokio::test]
    async fn proposed_create_reminder_records_a_typed_proposal_instead_of_creating() {
        let proposals = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = ProposedCreateReminderTool::new(proposals.clone(), "flight.prep");
        let out = tool
            .call(json!({"title": "Check visa", "in": "3d", "notes": "Before flying"}))
            .await
            .unwrap();
        assert!(out.contains("Reminder proposal recorded"), "{out}");
        let recorded = {
            let guard = proposals.lock().unwrap();
            assert_eq!(guard.len(), 1);
            guard.clone()
        };
        match &recorded[0] {
            DeliverAction::CreateReminder {
                title,
                due_at,
                notes,
                source,
                ..
            } => {
                assert_eq!(title, "Check visa");
                assert_eq!(notes.as_deref(), Some("Before flying"));
                assert_eq!(source, "rule:flight.prep");
                let expected = Utc::now() + TimeDelta::days(3);
                assert!((*due_at - expected).num_seconds().abs() < 30);
            }
            other => panic!("expected create_reminder proposal, got {other:?}"),
        }
        // Invalid arguments do not record a proposal.
        let err = tool
            .call(json!({"title": "x", "in": "0s"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        assert_eq!(proposals.lock().unwrap().len(), 1);
    }
}
