//! Concrete delivery transports behind [`Deliverer`]: desktop notifications,
//! email draft files, Home Assistant service calls, calendar events (stored in
//! Mimir's calendar and pushed to CalDAV when configured), reminders, and
//! approved memory forgets.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use mimir_agency::{
    AgencyError, DeliverAction, Deliverer, Ledger, NewCalendarEvent, Notifier, Reminder,
};
use mimir_core::config::Config;
use mimir_memory::Memory;

use crate::calendar_write::CalendarWriter;

/// Dispatches each [`DeliverAction`] to its configured transport.
pub struct SystemDeliverer {
    notifier: Arc<dyn Notifier>,
    config: Arc<Config>,
    memory: Arc<dyn Memory>,
    ledger: Ledger,
}

impl SystemDeliverer {
    /// Build a deliverer from the notifier, configuration, memory backend, and
    /// operational ledger (for approved reminder proposals).
    pub fn new(
        notifier: Arc<dyn Notifier>,
        config: Arc<Config>,
        memory: Arc<dyn Memory>,
        ledger: Ledger,
    ) -> Self {
        Self {
            notifier,
            config,
            memory,
            ledger,
        }
    }

    fn drafts_dir(&self) -> PathBuf {
        self.config
            .actions
            .drafts_dir
            .clone()
            .unwrap_or_else(|| self.config.data_dir().join("drafts"))
    }

    fn write_email_draft(
        &self,
        to: Option<&str>,
        subject: &str,
        body: &str,
    ) -> Result<PathBuf, AgencyError> {
        let dir = self.drafts_dir();
        std::fs::create_dir_all(&dir).map_err(|e| {
            AgencyError::Delivery(format!("creating drafts dir {}: {e}", dir.display()))
        })?;
        let mut content = String::new();
        if let Some(to) = to.map(header_value).filter(|value| !value.is_empty()) {
            content.push_str(&format!("To: {to}\r\n"));
        }
        content.push_str(&format!("Subject: {}\r\n", header_value(subject)));
        content.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
        content.push_str(body);
        if !body.ends_with('\n') {
            content.push_str("\r\n");
        }
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let path = dir.join(format!(
            "{stamp}-{}-{}.eml",
            filename_slug(subject),
            &id[..8]
        ));
        std::fs::write(&path, content)
            .map_err(|e| AgencyError::Delivery(format!("writing {}: {e}", path.display())))?;
        Ok(path)
    }

    async fn deliver_home_assistant(
        &self,
        service: &str,
        data: &serde_json::Value,
    ) -> Result<(), AgencyError> {
        let cfg = &self.config.actions.home_assistant;
        let base = cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AgencyError::Delivery("actions.home_assistant.base_url is not configured".into())
            })?;
        let token = resolve_secret(
            cfg.token.as_deref(),
            cfg.token_env.as_deref(),
            "actions.home_assistant.token",
        )?;
        let (domain, name) = service.split_once('.').ok_or_else(|| {
            AgencyError::Delivery(format!("invalid home_assistant service `{service}`"))
        })?;
        let url = format!(
            "{}/api/services/{}/{}",
            base.trim_end_matches('/'),
            domain,
            name
        );
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| AgencyError::Delivery(format!("HTTP client build failed: {e}")))?;
        let resp = http
            .post(&url)
            .bearer_auth(token)
            .json(data)
            .send()
            .await
            .map_err(|e| AgencyError::Delivery(format!("home assistant request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let body: String = resp
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            return Err(AgencyError::Delivery(format!(
                "home assistant returned HTTP {status}: {body}"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl Deliverer for SystemDeliverer {
    async fn deliver(&self, action: &DeliverAction) -> Result<(), AgencyError> {
        match action {
            DeliverAction::Notify { title, body } => self.notifier.notify(title, body).await,
            DeliverAction::EmailDraft { to, subject, body } => self
                .write_email_draft(to.as_deref(), subject, body)
                .map(|_| ()),
            DeliverAction::HomeAssistant { service, data } => {
                self.deliver_home_assistant(service, data).await
            }
            DeliverAction::CalendarEvent {
                title,
                starts_at,
                ends_at,
                description,
                location,
            } => {
                let draft = NewCalendarEvent::new(
                    title,
                    *starts_at,
                    *ends_at,
                    location.as_deref(),
                    Some(description.as_str()),
                    Utc::now(),
                )
                .map_err(|e| AgencyError::Delivery(format!("invalid calendar event: {e}")))?;
                CalendarWriter::new(
                    Arc::clone(&self.config),
                    self.ledger.clone(),
                    Arc::clone(&self.memory),
                )
                .create(draft)
                .await
                .map(|_| ())
            }
            DeliverAction::MemoryForget { document_id, .. } => {
                self.memory.delete_document(document_id).await.map_err(|e| {
                    AgencyError::Delivery(format!("forgetting document {document_id}: {e}"))
                })
            }
            DeliverAction::CreateReminder {
                title,
                due_at,
                notes,
                source_document,
                source,
            } => {
                let reminder = Reminder::from_proposal(
                    title,
                    *due_at,
                    source,
                    notes.as_deref(),
                    source_document.as_deref(),
                    Utc::now(),
                )
                .map_err(|e| AgencyError::Delivery(format!("creating reminder: {e}")))?;
                self.ledger
                    .create_reminder(&reminder)
                    .await
                    .map_err(|e| AgencyError::Delivery(format!("creating reminder: {e}")))?;
                Ok(())
            }
        }
    }
}

/// Make a value safe for a single email header line (no CR/LF, capped).
fn header_value(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn filename_slug(subject: &str) -> String {
    let mut slug = String::new();
    for ch in subject.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "draft".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Resolve a secret from an environment variable (when named) or a literal.
pub(crate) fn resolve_secret(
    literal: Option<&str>,
    env_name: Option<&str>,
    what: &str,
) -> Result<String, AgencyError> {
    if let Some(name) = env_name.map(str::trim).filter(|name| !name.is_empty()) {
        return match std::env::var(name) {
            Ok(value) if !value.is_empty() => Ok(value),
            Ok(_) => Err(AgencyError::Delivery(format!(
                "{what}: environment variable {name} is empty"
            ))),
            Err(_) => Err(AgencyError::Delivery(format!(
                "{what}: environment variable {name} is not set"
            ))),
        };
    }
    literal
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AgencyError::Delivery(format!("{what} is not configured")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use mimir_agency::RecordingNotifier;
    use mimir_memory::{FakeMemory, RetainDoc};
    use serde_json::json;
    use wiremock::matchers::{body_json, body_string_contains, header, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn deliverer_with(config: Config) -> SystemDeliverer {
        deliverer_with_memory(config, Arc::new(FakeMemory::new())).await
    }

    async fn deliverer_with_memory(config: Config, memory: Arc<dyn Memory>) -> SystemDeliverer {
        let ledger = Ledger::open_in_memory().await.unwrap();
        SystemDeliverer::new(
            Arc::new(RecordingNotifier::new()),
            Arc::new(config),
            memory,
            ledger,
        )
    }

    #[tokio::test]
    async fn memory_forget_deletes_the_document() {
        let memory = Arc::new(FakeMemory::new());
        memory
            .retain(RetainDoc::new("mimir:harness:old-fact").text("Outdated fact"))
            .await
            .unwrap();
        let deliverer = deliverer_with_memory(Config::default(), memory.clone()).await;
        assert_eq!(memory.document_count(), 1);
        deliverer
            .deliver(&DeliverAction::MemoryForget {
                document_id: "mimir:harness:old-fact".into(),
                reason: "No longer true".into(),
            })
            .await
            .unwrap();
        assert_eq!(memory.document_count(), 0);
        // Deletion is idempotent: retrying after a missing document succeeds.
        deliverer
            .deliver(&DeliverAction::MemoryForget {
                document_id: "mimir:harness:old-fact".into(),
                reason: "No longer true".into(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn email_draft_writes_an_eml_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.paths.data_dir = Some(dir.path().join("data"));
        let deliverer = deliverer_with(config).await;
        deliverer
            .deliver(&DeliverAction::EmailDraft {
                to: Some("me@example.com".into()),
                subject: "Check in\nfor flight".into(),
                body: "Pack a raincoat.".into(),
            })
            .await
            .unwrap();
        let drafts = dir.path().join("data").join("drafts");
        let entries: Vec<PathBuf> = std::fs::read_dir(&drafts)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let content = std::fs::read_to_string(&entries[0]).unwrap();
        assert!(content.contains("To: me@example.com\r\n"), "{content}");
        assert!(
            content.contains("Subject: Check in for flight\r\n"),
            "{content}"
        );
        assert!(content.ends_with("Pack a raincoat.\r\n"), "{content}");
    }

    #[tokio::test]
    async fn home_assistant_posts_service_data_with_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/services/notify/phone"))
            .and(header("authorization", "Bearer ha-token"))
            .and(body_json(json!({"message": "hi"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.home_assistant.base_url = Some(server.uri());
        config.actions.home_assistant.token = Some("ha-token".into());
        deliverer_with(config)
            .await
            .deliver(&DeliverAction::HomeAssistant {
                service: "notify.phone".into(),
                data: json!({"message": "hi"}),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn calendar_delivery_puts_a_vevent_and_records_the_event() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path_regex(r"^/cal/mimir-[0-9a-f]+\.ics$"))
            .and(header("authorization", "Bearer cal-token"))
            .and(header("if-none-match", "*"))
            .and(body_string_contains("BEGIN:VEVENT"))
            .and(body_string_contains("SUMMARY:Check in: Flight NZ123"))
            .and(body_string_contains("LOCATION:Auckland Airport"))
            .and(body_string_contains("DTSTART:20261220T090000Z"))
            .respond_with(ResponseTemplate::new(201).insert_header("etag", "\"e1\""))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.calendar.url = Some(format!("{}/cal/", server.uri()));
        config.actions.calendar.token = Some("cal-token".into());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = SystemDeliverer::new(
            Arc::new(RecordingNotifier::new()),
            Arc::new(config),
            Arc::new(FakeMemory::new()),
            ledger.clone(),
        );
        let starts = DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        deliverer
            .deliver(&DeliverAction::CalendarEvent {
                title: "Check in: Flight NZ123".into(),
                starts_at: starts,
                ends_at: starts + chrono::Duration::minutes(30),
                description: "Bring passport".into(),
                location: Some("Auckland Airport".into()),
            })
            .await
            .unwrap();
        let events = ledger.events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Check in: Flight NZ123");
        assert_eq!(events[0].location.as_deref(), Some("Auckland Airport"));
        assert!(
            events[0]
                .href
                .as_deref()
                .is_some_and(|href| href.ends_with(".ics")),
            "{:?}",
            events[0].href
        );
    }

    #[tokio::test]
    async fn calendar_delivery_without_caldav_stores_a_local_event() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = SystemDeliverer::new(
            Arc::new(RecordingNotifier::new()),
            Arc::new(Config::default()),
            Arc::new(FakeMemory::new()),
            ledger.clone(),
        );
        let starts = DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        deliverer
            .deliver(&DeliverAction::CalendarEvent {
                title: "Flat viewing".into(),
                starts_at: starts,
                ends_at: starts + chrono::Duration::minutes(30),
                description: String::new(),
                location: Some("Lavender Hill, Clapham".into()),
            })
            .await
            .unwrap();
        let events = ledger.events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].href.is_none());
        assert_eq!(events[0].account, "mimir");
    }

    #[tokio::test]
    async fn invalid_calendar_events_are_rejected_by_the_deliverer() {
        let deliverer = deliverer_with(Config::default()).await;
        let starts = DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let err = deliverer
            .deliver(&DeliverAction::CalendarEvent {
                title: "x".into(),
                starts_at: starts,
                ends_at: starts,
                description: String::new(),
                location: None,
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("end must be after its start"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn home_assistant_errors_surface_http_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/services/notify/phone"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.home_assistant.base_url = Some(server.uri());
        config.actions.home_assistant.token = Some("bad".into());
        let err = deliverer_with(config)
            .await
            .deliver(&DeliverAction::HomeAssistant {
                service: "notify.phone".into(),
                data: json!({}),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 401"), "{err}");
    }

    #[tokio::test]
    async fn unconfigured_integrations_report_configuration_errors() {
        let deliverer = deliverer_with(Config::default()).await;
        let err = deliverer
            .deliver(&DeliverAction::HomeAssistant {
                service: "notify.phone".into(),
                data: json!({}),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("base_url"), "{err}");
    }

    #[tokio::test]
    async fn create_reminder_delivery_creates_the_reminder_in_the_ledger() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = SystemDeliverer::new(
            Arc::new(RecordingNotifier::new()),
            Arc::new(Config::default()),
            Arc::new(FakeMemory::new()),
            ledger.clone(),
        );
        let due_at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let due_at = DateTime::parse_from_rfc3339(&due_at)
            .unwrap()
            .with_timezone(&Utc);
        deliverer
            .deliver(&DeliverAction::CreateReminder {
                title: "Check visa".into(),
                due_at,
                notes: Some("From the email".into()),
                source_document: Some("mimir:email:1".into()),
                source: "rule:flight.prep".into(),
            })
            .await
            .unwrap();
        let reminders = ledger.reminders(false, 10).await.unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0].title, "Check visa");
        assert_eq!(reminders[0].due_at, due_at);
        assert_eq!(reminders[0].notes.as_deref(), Some("From the email"));
        assert_eq!(reminders[0].source, "rule:flight.prep");
        assert_eq!(reminders[0].status, mimir_agency::ReminderStatus::Pending);
    }
}
