//! Binary-level typed tools backed by Mimir's own state (the ledger).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mimir_agency::Ledger;
use mimir_core::tools::{Tool, ToolError};
use serde_json::{Value, json};

/// Tool name: search Mimir's calendar ledger.
pub const TOOL_CALENDAR_SEARCH: &str = "calendar_search";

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
