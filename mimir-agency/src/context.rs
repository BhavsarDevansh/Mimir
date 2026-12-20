//! Deterministic context packs: structured facts Rust gathers before the LLM
//! drafts, so the model reasons over known data instead of fetching it.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::AgencyError;
use crate::event::CalendarEvent;
use crate::ledger::Ledger;
use crate::rule::{ContextSource, parse_duration};
use crate::trigger::Trigger;

/// A named block of context assembled deterministically for a rule draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBlock {
    /// Source label (`calendar_window`, `weather`, …).
    pub source: String,
    /// Human-readable context text handed to the agent.
    pub text: String,
}

/// Builds context blocks that need an external source (weather, …).
#[async_trait]
pub trait ContextProvider: Send + Sync {
    /// Build a block for `source`, or `Ok(None)` when the source is not
    /// applicable or unavailable.
    async fn gather(
        &self,
        source: &ContextSource,
        trigger: &Trigger,
        rule_name: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<ContextBlock>, AgencyError>;
}

/// A provider that supplies no external context.
#[derive(Debug, Default)]
pub struct NoopContextProvider;

#[async_trait]
impl ContextProvider for NoopContextProvider {
    async fn gather(
        &self,
        _source: &ContextSource,
        _trigger: &Trigger,
        _rule_name: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<ContextBlock>, AgencyError> {
        Ok(None)
    }
}

/// Gather every context source declared by a rule.
///
/// `calendar_window` is built from the ledger in Rust; other sources are
/// delegated to `provider`. A failing source is logged and skipped so one
/// unavailable external API never blocks a decision.
pub async fn gather_context(
    ledger: &Ledger,
    sources: &[ContextSource],
    trigger: &Trigger,
    rule_name: &str,
    now: DateTime<Utc>,
    provider: &dyn ContextProvider,
) -> Vec<ContextBlock> {
    let mut blocks = Vec::new();
    for source in sources {
        match source {
            ContextSource::CalendarWindow { before, after } => {
                match calendar_window_block(
                    ledger,
                    before.as_deref(),
                    after.as_deref(),
                    trigger,
                    now,
                )
                .await
                {
                    Ok(block) => blocks.push(block),
                    Err(e) => warn!(error = %e, "calendar context pack failed"),
                }
            }
            other => match provider.gather(other, trigger, rule_name, now).await {
                Ok(Some(block)) => blocks.push(block),
                Ok(None) => {}
                Err(e) => warn!(error = %e, "context provider failed"),
            },
        }
    }
    blocks
}

async fn calendar_window_block(
    ledger: &Ledger,
    before: Option<&str>,
    after: Option<&str>,
    trigger: &Trigger,
    now: DateTime<Utc>,
) -> Result<ContextBlock, AgencyError> {
    let before = parse_chrono_duration(before.unwrap_or("6h"), "context.before")?;
    let after = parse_chrono_duration(after.unwrap_or("24h"), "context.after")?;
    let anchor = trigger.anchor().unwrap_or(now);
    let from = anchor.checked_sub_signed(before).unwrap_or(anchor);
    let to = anchor.checked_add_signed(after).unwrap_or(anchor);
    let events = ledger.occurrences_between(from, to).await?;
    Ok(ContextBlock {
        source: "calendar_window".into(),
        text: render_calendar_window(&events, from, to),
    })
}

fn parse_chrono_duration(raw: &str, what: &str) -> Result<chrono::Duration, AgencyError> {
    let duration = parse_duration(raw).map_err(|e| AgencyError::Rule(format!("{what}: {e}")))?;
    chrono::Duration::from_std(duration).map_err(|e| AgencyError::Rule(format!("{what}: {e}")))
}

fn render_calendar_window(
    events: &[CalendarEvent],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> String {
    let header = format!(
        "Calendar from {} to {} (UTC):",
        from.format("%Y-%m-%d %H:%M"),
        to.format("%Y-%m-%d %H:%M")
    );
    if events.is_empty() {
        return format!("{header} no other events.");
    }
    let mut lines = vec![header];
    for event in events {
        let end = event
            .ends_at
            .map(|end| format!("–{}", end.format("%H:%M")))
            .unwrap_or_default();
        let location = event
            .location
            .as_ref()
            .map(|loc| format!(" at {loc}"))
            .unwrap_or_default();
        lines.push(format!(
            "- {}{} {} ({}){} [id: {}]",
            event.starts_at.format("%Y-%m-%d %H:%M"),
            end,
            event.title,
            event.event_kind.as_str(),
            location,
            event.id
        ));
    }
    let mut conflicts = Vec::new();
    for (index, first) in events.iter().enumerate() {
        let Some(first_end) = first.ends_at else {
            continue;
        };
        for second in events.iter().skip(index + 1) {
            if second.starts_at >= first_end {
                break;
            }
            conflicts.push(format!("{} overlaps {}", first.title, second.title));
        }
    }
    if !conflicts.is_empty() {
        lines.push(format!("Conflicts: {}", conflicts.join("; ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::RuleSet;
    use crate::trigger::{EventUpcoming, TriggerKind, TriggerPayload};

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event_trigger() -> Trigger {
        Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:test",
            at("2026-12-20T08:00:00Z"),
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: at("2026-12-20T10:00:00Z"),
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: None,
            }),
        )
    }

    fn sample(uid: &str, title: &str, starts: &str, ends: &str) -> CalendarEvent {
        CalendarEvent {
            id: format!("calendar:default:{uid}"),
            account: "default".into(),
            source: "calendar:default".into(),
            key: uid.into(),
            href: None,
            uid: Some(uid.into()),
            title: title.into(),
            starts_at: at(starts),
            ends_at: Some(at(ends)),
            location: None,
            description: None,
            status: None,
            recurrence_rule: None,
            timezone: None,
            exdates: vec![],
            overrides: vec![],
            attendees: vec![],
            organizer: None,
            event_kind: crate::event::EventKind::Appointment,
            document_id: format!("mimir:calendar:default:{uid}"),
        }
    }

    #[tokio::test]
    async fn calendar_window_block_lists_events_and_conflicts() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-20T08:00:00Z");
        ledger
            .upsert_event(
                &sample(
                    "conflict",
                    "Dentist",
                    "2026-12-20T09:30:00Z",
                    "2026-12-20T10:15:00Z",
                ),
                now,
            )
            .await
            .unwrap();
        ledger
            .upsert_event(
                &sample(
                    "later",
                    "Lunch",
                    "2026-12-20T12:00:00Z",
                    "2026-12-20T13:00:00Z",
                ),
                now,
            )
            .await
            .unwrap();
        ledger
            .upsert_event(
                &sample(
                    "far",
                    "Next week",
                    "2026-12-30T09:00:00Z",
                    "2026-12-30T10:00:00Z",
                ),
                now,
            )
            .await
            .unwrap();
        ledger
            .upsert_event(
                &sample(
                    "flight",
                    "Flight NZ123",
                    "2026-12-20T10:00:00Z",
                    "2026-12-20T11:00:00Z",
                ),
                now,
            )
            .await
            .unwrap();

        let source = ContextSource::CalendarWindow {
            before: None,
            after: None,
        };
        let blocks = gather_context(
            &ledger,
            &[source],
            &event_trigger(),
            "flight.prep",
            now,
            &NoopContextProvider,
        )
        .await;
        assert_eq!(blocks.len(), 1);
        let text = &blocks[0].text;
        assert!(text.contains("Dentist"), "{text}");
        assert!(text.contains("Lunch"), "{text}");
        assert!(
            !text.contains("Next week"),
            "outside the default window: {text}"
        );
        assert!(text.contains("Conflicts: "), "{text}");
        assert!(text.contains("Flight NZ123"), "{text}");
    }

    #[test]
    fn context_source_validates_durations() {
        let rule = r#"
name = "flight.prep"
[trigger]
kind = "event_upcoming"
[[context]]
type = "calendar_window"
before = "bananas"
[policy]
mode = "managed"
[action]
type = "notify"
title = "t"
body = "b"
"#;
        assert!(RuleSet::parse_rule(rule).is_err());
        let good = rule.replace("bananas", "2h");
        assert!(RuleSet::parse_rule(&good).is_ok());
    }
}
