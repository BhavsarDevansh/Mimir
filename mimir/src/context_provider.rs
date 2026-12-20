//! External context providers for rule `[context]` packs (weather via wttr.in).

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mimir_agency::rule::{render_template, template_vars};
use mimir_agency::{
    AgencyError, ContextBlock, ContextProvider, ContextSource, Trigger, TriggerPayload,
};
use mimir_core::tools::builtins::fetch_weather_summary;

/// The daemon's context provider: builds weather blocks through wttr.in.
pub struct SystemContextProvider {
    http: reqwest::Client,
}

impl SystemContextProvider {
    /// Build a provider with a 10-second HTTP timeout.
    pub fn new() -> Result<Self, AgencyError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AgencyError::Agent(format!("context HTTP client build failed: {e}")))?;
        Ok(Self { http })
    }
}

#[async_trait]
impl ContextProvider for SystemContextProvider {
    async fn gather(
        &self,
        source: &ContextSource,
        trigger: &Trigger,
        rule_name: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<ContextBlock>, AgencyError> {
        match source {
            ContextSource::Weather { location } => {
                let location = weather_location(location.as_deref(), trigger, rule_name);
                if location.is_empty() {
                    return Ok(None);
                }
                match fetch_weather_summary(&self.http, &location).await {
                    Ok(summary) => Ok(Some(ContextBlock {
                        source: "weather".into(),
                        text: format!("Weather at {location}: {summary}"),
                    })),
                    Err(e) => {
                        tracing::warn!(error = %e, location = %location, "weather context unavailable");
                        Ok(None)
                    }
                }
            }
            // Calendar windows are built in-process from the ledger.
            ContextSource::CalendarWindow { .. } => Ok(None),
        }
    }
}

/// Resolve the weather location: a rendered template, or the event location.
fn weather_location(template: Option<&str>, trigger: &Trigger, rule_name: &str) -> String {
    match template {
        Some(template) => {
            let vars = template_vars(trigger, rule_name);
            render_template(template, &vars).trim().to_string()
        }
        None => match &trigger.payload {
            TriggerPayload::EventUpcoming(event) => event
                .location
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            _ => String::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_agency::{EventUpcoming, TriggerKind, TriggerPayload};

    fn trigger(location: Option<&str>) -> Trigger {
        let now = DateTime::parse_from_rfc3339("2026-12-20T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:test",
            now,
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: now,
                ends_at: None,
                location: location.map(str::to_string),
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: None,
            }),
        )
    }

    #[test]
    fn weather_location_defaults_to_event_location_or_template() {
        assert_eq!(
            weather_location(None, &trigger(Some("Wellington")), "rule"),
            "Wellington"
        );
        assert_eq!(weather_location(None, &trigger(None), "rule"), "");
        assert_eq!(
            weather_location(
                Some("{{location}} Airport"),
                &trigger(Some("Auckland")),
                "rule"
            ),
            "Auckland Airport"
        );
    }
}
