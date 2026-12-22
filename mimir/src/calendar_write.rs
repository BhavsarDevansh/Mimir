//! Creating calendar events: validate the draft, retain its memory document,
//! push it to the configured CalDAV calendar, and record it in the ledger's
//! calendar.
//!
//! Mimir keeps its own calendar in the ledger, so an event created through the
//! `create_calendar_event` tool or a rule delivery is searchable by
//! `calendar_search`, fires `event_upcoming` rules, and lands in Hindsight as
//! a calendar document even when no external calendar is configured. When
//! `[actions.calendar]` is set, the same event is also written to that CalDAV
//! collection so it appears on the user's real calendar.

use std::sync::Arc;

use chrono::Utc;
use mimir_agency::{AgencyError, CalendarEvent, Ledger, NewCalendarEvent};
use mimir_calendar::{CalDavAuth, CalDavClient, CalendarError, format_vevent};
use mimir_core::config::{CalendarActionConfig, Config};
use mimir_memory::Memory;

use crate::delivery::resolve_secret;

/// A calendar event that was created.
#[derive(Debug, Clone)]
pub struct CreatedCalendarEvent {
    /// The operational record stored in the ledger.
    pub event: CalendarEvent,
    /// Whether the event was also written to the configured CalDAV calendar.
    pub pushed_to_caldav: bool,
}

/// Creates calendar events for the daemon's deliverer and the agent tools.
#[derive(Clone)]
pub struct CalendarWriter {
    config: Arc<Config>,
    ledger: Ledger,
    memory: Arc<dyn Memory>,
}

impl CalendarWriter {
    /// Build a writer over the config, ledger, and memory backend.
    pub fn new(config: Arc<Config>, ledger: Ledger, memory: Arc<dyn Memory>) -> Self {
        Self {
            config,
            ledger,
            memory,
        }
    }

    /// The account label Mimir-created events are stored under.
    pub fn account(&self) -> String {
        self.config.actions.calendar.account_label()
    }

    /// Create (or update) `draft` as a calendar event and return its record.
    ///
    /// The event key is derived from the account and the event's own fields,
    /// so retrying the same delivery updates one record instead of creating
    /// duplicates. The CalDAV write happens before anything is stored, so a
    /// failed external write leaves no half-created event for a retry to
    /// duplicate.
    pub async fn create(
        &self,
        draft: NewCalendarEvent,
    ) -> Result<CreatedCalendarEvent, AgencyError> {
        let now = Utc::now();
        let account = self.account();
        let key = draft.key(&account);
        let href = self.push_caldav(&key, &draft).await?;
        let event = draft.into_event(&account, &key, href.as_deref());
        // Retain the memory document before storing the record, matching the
        // calendar ingest order: if memory is unreachable nothing is stored and
        // the delivery can be retried cleanly.
        self.memory.retain(event.to_retain_doc()).await?;
        self.ledger.upsert_event(&event, now).await?;
        Ok(CreatedCalendarEvent {
            event,
            pushed_to_caldav: href.is_some(),
        })
    }

    /// PUT the event to the configured CalDAV collection, returning its href.
    async fn push_caldav(
        &self,
        key: &str,
        draft: &NewCalendarEvent,
    ) -> Result<Option<String>, AgencyError> {
        let cfg = &self.config.actions.calendar;
        if !cfg.is_configured() {
            return Ok(None);
        }
        let url = cfg
            .url
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .trim_end_matches('/');
        let auth = calendar_auth(cfg)?;
        let client = CalDavClient::with_default_http(auth)
            .map_err(|e| AgencyError::Delivery(format!("caldav client: {e}")))?;
        let href = format!("{url}/{key}.ics");
        let ical = format_vevent(
            key,
            &draft.title,
            draft.starts_at,
            draft.ends_at,
            draft.description.as_deref(),
            draft.location.as_deref(),
        );
        match client.put_event(&href, &ical, None).await {
            Ok(_) => Ok(Some(href)),
            // The key is content-addressed, so a 412 on our own href means a
            // previous attempt (or the calendar itself) already holds this
            // event: a retry converges instead of failing forever.
            Err(CalendarError::PreconditionFailed) => Ok(Some(href)),
            Err(e) => Err(AgencyError::Delivery(format!(
                "calendar write-back failed: {e}"
            ))),
        }
    }
}

/// Build the CalDAV auth from the calendar action config (bearer token first,
/// else HTTP Basic username + password).
pub(crate) fn calendar_auth(cfg: &CalendarActionConfig) -> Result<CalDavAuth, AgencyError> {
    let token_env = cfg
        .token_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let token = if let Some(name) = token_env {
        Some(resolve_secret(None, Some(name), "actions.calendar.token")?)
    } else {
        cfg.token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    if let Some(token) = token {
        return Ok(CalDavAuth::Bearer { token });
    }
    let Some(username) = cfg
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    else {
        return Err(AgencyError::Delivery(
            "actions.calendar needs username+password or a token".into(),
        ));
    };
    let password = resolve_secret(
        cfg.password.as_deref(),
        cfg.password_env.as_deref(),
        "actions.calendar.password",
    )?;
    Ok(CalDavAuth::Basic {
        username: username.to_string(),
        password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone};
    use mimir_memory::FakeMemory;
    use wiremock::matchers::{body_string_contains, header, method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn at(ts: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn draft() -> NewCalendarEvent {
        NewCalendarEvent::new(
            "Flat viewing",
            at("2026-12-22T17:00:00Z"),
            at("2026-12-22T17:30:00Z"),
            Some("Lavender Hill, Clapham"),
            Some("Bring the deposit proof"),
            Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn creates_a_local_event_without_caldav_configured() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let memory = Arc::new(FakeMemory::new());
        let writer = CalendarWriter::new(
            Arc::new(Config::default()),
            ledger.clone(),
            Arc::clone(&memory) as Arc<dyn Memory>,
        );
        let created = writer.create(draft()).await.unwrap();
        assert!(!created.pushed_to_caldav);
        assert!(created.event.id.starts_with("calendar:mimir:mimir-"));
        assert_eq!(
            created.event.location.as_deref(),
            Some("Lavender Hill, Clapham")
        );
        let stored = ledger.events().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, created.event.id);
        // The event is retained in memory under its calendar document id,
        // tagged as a calendar event with its location in the prose.
        assert_eq!(memory.document_count(), 1);
        let (tags, content) = memory.document(&created.event.document_id).unwrap();
        assert!(tags.contains(&"src:calendar".to_string()), "{tags:?}");
        assert!(
            content.iter().any(
                |line| line.contains("Flat viewing") && line.contains("Lavender Hill, Clapham")
            ),
            "{content:?}"
        );
        // Retrying the same event updates one record rather than duplicating.
        let again = writer.create(draft()).await.unwrap();
        assert_eq!(again.event.id, created.event.id);
        assert_eq!(ledger.events().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn writes_the_event_to_caldav_when_configured() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path_regex(r"^/cal/mimir-[0-9a-f]+\.ics$"))
            .and(header("authorization", "Bearer cal-token"))
            .and(body_string_contains("SUMMARY:Flat viewing"))
            .and(body_string_contains("LOCATION:Lavender Hill\\, Clapham"))
            .respond_with(ResponseTemplate::new(201).insert_header("etag", "\"e1\""))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.calendar.url = Some(format!("{}/cal/", server.uri()));
        config.actions.calendar.token = Some("cal-token".into());
        config.actions.calendar.account = Some("personal".into());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let writer = CalendarWriter::new(
            Arc::new(config),
            ledger.clone(),
            Arc::new(FakeMemory::new()),
        );
        let created = writer.create(draft()).await.unwrap();
        assert!(created.pushed_to_caldav);
        assert_eq!(created.event.account, "personal");
        assert_eq!(
            created.event.href.as_deref(),
            Some(format!("{}/cal/{}.ics", server.uri(), created.event.key).as_str())
        );
        let stored = ledger.events().await.unwrap();
        assert_eq!(stored[0].account, "personal");
    }

    #[tokio::test]
    async fn an_existing_caldav_resource_counts_as_written() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path_regex(r"^/cal/mimir-[0-9a-f]+\.ics$"))
            .respond_with(ResponseTemplate::new(412))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.calendar.url = Some(format!("{}/cal/", server.uri()));
        config.actions.calendar.token = Some("cal-token".into());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let writer = CalendarWriter::new(
            Arc::new(config),
            ledger.clone(),
            Arc::new(FakeMemory::new()),
        );
        let created = writer.create(draft()).await.unwrap();
        assert!(
            created.pushed_to_caldav,
            "412 means the event already exists"
        );
        assert_eq!(ledger.events().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_caldav_failure_stores_nothing_so_a_retry_can_create_it() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path_regex(r"^/cal/mimir-[0-9a-f]+\.ics$"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.actions.calendar.url = Some(format!("{}/cal/", server.uri()));
        config.actions.calendar.token = Some("cal-token".into());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let memory = Arc::new(FakeMemory::new());
        let writer = CalendarWriter::new(
            Arc::new(config),
            ledger.clone(),
            Arc::clone(&memory) as Arc<dyn Memory>,
        );
        let err = writer.create(draft()).await.unwrap_err();
        assert!(
            err.to_string().contains("calendar write-back failed"),
            "{err}"
        );
        assert!(ledger.events().await.unwrap().is_empty());
        assert_eq!(memory.document_count(), 0);
    }

    #[tokio::test]
    async fn caldav_config_without_credentials_is_a_configuration_error() {
        let mut config = Config::default();
        config.actions.calendar.url = Some("https://cal.example/cal/".into());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let writer = CalendarWriter::new(Arc::new(config), ledger, Arc::new(FakeMemory::new()));
        let err = writer.create(draft()).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("actions.calendar needs username+password or a token"),
            "{err}"
        );
    }
}
