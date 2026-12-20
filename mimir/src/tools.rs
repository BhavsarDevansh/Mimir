//! Binary-level typed tools backed by Mimir's own state (the ledger).

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use mimir_agency::reminder::MAX_REMINDER_HORIZON_DAYS;
use mimir_agency::{AgencyError, Ledger, Reminder, parse_duration};
use mimir_core::tools::{Tool, ToolError};
use serde_json::{Value, json};

/// Tool name: search Mimir's calendar ledger.
pub const TOOL_CALENDAR_SEARCH: &str = "calendar_search";
/// Tool name: schedule an internal Mimir reminder.
pub const TOOL_CREATE_REMINDER: &str = "create_reminder";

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

#[async_trait]
impl Tool for CreateReminderTool {
    fn name(&self) -> &str {
        TOOL_CREATE_REMINDER
    }

    fn description(&self) -> &str {
        "Create an internal reminder that Mimir will surface at the due time. Use it when the user asks to be reminded (e.g. 'remind me in 3 days') or when you spot a follow-up worth scheduling. Give either `due_at` (RFC 3339) or `in` (a duration from now such as '3d' or '2h 30m')."
    }

    fn parameters(&self) -> Value {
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

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let now = Utc::now();
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs("missing required string `title`".into()))?;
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
        let reminder = Reminder::new(title, due_at, "tool", notes, source_document, now).map_err(
            |e| match e {
                AgencyError::InvalidInput(message) => ToolError::InvalidArgs(message),
                other => ToolError::Failed(other.to_string()),
            },
        )?;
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
}
