//! The daemon's loopback HTTP API: CLI endpoints, the Hindsight webhook
//! receiver, and calendar ingestion.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use mimir_agency::webhook::{HindsightWebhookEvent, verify_signature};
use mimir_agency::{AgencyError, CalendarDeletion, CalendarEvent, RuleSet, Trigger};
use mimir_memory::Memory;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use mimir_core::Config;

/// Shared daemon state.
pub struct AppState {
    /// The agency engine.
    pub engine: Arc<mimir_agency::AgencyEngine>,
    /// The loaded configuration.
    pub config: Arc<Config>,
    /// The memory backend.
    pub memory: Arc<dyn Memory>,
    /// Trigger channel into the worker.
    pub trigger_tx: mpsc::UnboundedSender<Trigger>,
    /// Shutdown signal.
    pub shutdown_tx: watch::Sender<bool>,
}

/// API error mapped to an HTTP status + JSON body.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<AgencyError> for ApiError {
    fn from(err: AgencyError) -> Self {
        let status = match &err {
            AgencyError::NotFound(_) => StatusCode::NOT_FOUND,
            AgencyError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            AgencyError::InvalidState(_) => StatusCode::CONFLICT,
            AgencyError::Memory(_) | AgencyError::Notify(_) | AgencyError::Delivery(_) => {
                StatusCode::BAD_GATEWAY
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, err.to_string())
    }
}

impl From<mimir_memory::MemoryError> for ApiError {
    fn from(err: mimir_memory::MemoryError) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

/// Build the daemon router.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/shutdown", post(shutdown))
        .route("/inbox", get(inbox))
        .route("/approve/{id}", post(approve))
        .route("/reject/{id}", post(reject))
        .route("/retry/{id}", post(retry))
        .route("/ingest/calendar", post(ingest_calendar))
        .route("/events", get(events))
        .route("/decisions", get(decisions))
        .route("/trigger", post(submit_trigger))
        .route("/reload", post(reload_rules))
        .route("/hooks/hindsight", post(hindsight_webhook))
        .with_state(state)
}

async fn status(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let pending = state.engine.pending_approvals().await?.len();
    let outbox = state.engine.ledger().outbox_status_counts().await?;
    Ok(Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "bank": state.config.memory.bank,
        "hindsight_url": state.config.memory.hindsight_url,
        "listen": state.config.daemon.listen,
        "rules": state.engine.rule_count(),
        "pending_approvals": pending,
        "outbox_pending": outbox.get("pending").copied().unwrap_or(0),
        "outbox_failed": outbox.get("failed").copied().unwrap_or(0),
    })))
}

async fn shutdown(State(state): State<Arc<AppState>>) -> Json<Value> {
    let _ = state.shutdown_tx.send(true);
    Json(json!({ "ok": true, "shutting_down": true }))
}

#[derive(Debug, Deserialize)]
struct InboxQuery {
    all: Option<bool>,
    limit: Option<u32>,
}

async fn reload_rules(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let rules = RuleSet::from_dir(&state.config.rules_dir()).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("could not load rules: {e}"),
        )
    })?;
    let count = rules.len();
    state.engine.replace_rules(rules);
    info!(rules = count, "rules reloaded");
    Ok(Json(json!({ "ok": true, "rules": count })))
}

async fn inbox(
    State(state): State<Arc<AppState>>,
    Query(query): Query<InboxQuery>,
) -> Result<Json<Value>, ApiError> {
    let approvals = if query.all.unwrap_or(false) {
        let limit = query.limit.unwrap_or(20).min(200);
        state.engine.ledger().approvals(limit).await?
    } else {
        state.engine.pending_approvals().await?
    };
    Ok(Json(json!({ "approvals": approvals })))
}

async fn approve(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let approval = state.engine.approve(&id).await?;
    info!(approval_id = %id, "approval executed");
    Ok(Json(json!({ "approval": approval })))
}

async fn reject(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let approval = state.engine.reject(&id).await?;
    info!(approval_id = %id, "approval rejected");
    Ok(Json(json!({ "approval": approval })))
}

async fn retry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let approval = state.engine.retry_approval(&id).await?;
    info!(approval_id = %id, "failed approval delivery retried");
    Ok(Json(json!({ "approval": approval })))
}

#[derive(Debug, Deserialize)]
struct CalendarIngestRequest {
    #[serde(default)]
    events: Vec<CalendarEvent>,
    #[serde(default)]
    deleted: Vec<CalendarDeletion>,
}

async fn ingest_calendar(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CalendarIngestRequest>,
) -> Result<Json<Value>, ApiError> {
    let now = Utc::now();
    let ledger = state.engine.ledger();
    let mut stored = 0usize;
    let mut cancelled = 0usize;
    let mut deleted_count = 0usize;

    for event in request.events {
        if event.is_cancelled() {
            // A cancellation update tombstones the stored record and its
            // memory document, so a cancelled event stops being triggered.
            cancelled += 1;
            if let Some(existing) = ledger.event_by_id(&event.id).await? {
                state.memory.delete_document(&existing.document_id).await?;
                ledger.delete_event(&existing.id).await?;
            }
            continue;
        }
        // Retain first: if memory is unreachable, nothing is stored and the
        // import can be retried cleanly.
        state.memory.retain(event.to_retain_doc()).await?;
        ledger.upsert_event(&event, now).await?;
        stored += 1;
    }

    for deletion in request.deleted {
        let Some(existing) = ledger
            .event_by_href(&deletion.account, &deletion.href)
            .await?
        else {
            continue;
        };
        // Same ordering as retain: remove the memory document first so a
        // failure leaves the event row in place for the next sync to retry.
        state.memory.delete_document(&existing.document_id).await?;
        ledger.delete_event(&existing.id).await?;
        deleted_count += 1;
    }

    Ok(Json(json!({
        "stored": stored,
        "cancelled": cancelled,
        "deleted": deleted_count,
    })))
}

async fn events(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let events = state.engine.ledger().events().await?;
    Ok(Json(json!({ "events": events })))
}

#[derive(Debug, Deserialize)]
struct DecisionsQuery {
    limit: Option<u32>,
}

async fn decisions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DecisionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(20).clamp(1, 200);
    let decisions = state.engine.ledger().decisions(limit).await?;
    Ok(Json(json!({ "decisions": decisions })))
}

async fn submit_trigger(
    State(state): State<Arc<AppState>>,
    Json(trigger): Json<Trigger>,
) -> Result<Json<Value>, ApiError> {
    let inserted = state.engine.submit_trigger(&trigger).await?;
    if inserted {
        let _ = state.trigger_tx.send(trigger.clone());
    }
    Ok(Json(json!({
        "ok": true,
        "submitted": inserted,
        "duplicate": !inserted,
        "trigger_id": trigger.id,
    })))
}

async fn hindsight_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let secret = state
        .config
        .daemon
        .webhook_secret
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    if let Some(secret) = secret {
        let header_str = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let v1 = header_str("x-hindsight-signature");
        let v2 = header_str("x-hindsight-signature-v2");
        let valid = verify_signature(
            secret,
            &body,
            v1.as_deref(),
            v2.as_deref(),
            Utc::now().timestamp(),
        );
        if !valid {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "invalid or missing Hindsight webhook signature",
            ));
        }
    }

    let event: HindsightWebhookEvent = serde_json::from_slice(&body).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("invalid webhook body: {e}"),
        )
    })?;
    // Webhooks are per-bank, but guard against a delivery meant for another
    // bank reaching this daemon's memory context.
    if !event.bank_id.is_empty() && event.bank_id != state.config.memory.bank {
        return Ok(Json(json!({
            "ok": true,
            "ignored": true,
            "reason": "bank mismatch",
        })));
    }
    let now = Utc::now();
    let fresh = state
        .engine
        .ledger()
        .insert_webhook_event(&event.event_id, &event.event, now)
        .await?;
    if !fresh {
        return Ok(Json(json!({ "ok": true, "duplicate": true })));
    }
    let trigger = event.to_trigger();
    let inserted = state.engine.submit_trigger(&trigger).await?;
    if inserted {
        let _ = state.trigger_tx.send(trigger.clone());
    }
    info!(
        event = %event.event,
        event_id = %event.event_id,
        submitted = inserted,
        "hindsight webhook accepted"
    );
    Ok(Json(json!({
        "ok": true,
        "duplicate": false,
        "submitted": inserted,
        "trigger_id": trigger.id,
    })))
}

/// Log a startup warning when the webhook receiver has no signing secret.
pub fn warn_if_unsecured_webhook(config: &Config) {
    if config
        .daemon
        .webhook_secret
        .as_deref()
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        warn!(
            "daemon.webhook_secret is not set; /hooks/hindsight accepts unverified local requests"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use mimir_agency::trigger::EventUpcoming;
    use mimir_agency::{
        AgencyEngine, AgencyError, AgentRunOutput, AgentRunRequest, AgentRunner, Clock, FixedClock,
        Ledger, RecordingNotifier, RuleSet, TriggerKind, TriggerPayload,
    };
    use mimir_memory::FakeMemory;
    use std::time::Duration;
    use tower::ServiceExt;

    struct FakeAgent;

    #[async_trait::async_trait]
    impl AgentRunner for FakeAgent {
        async fn run(&self, _request: AgentRunRequest) -> Result<AgentRunOutput, AgencyError> {
            Ok(AgentRunOutput {
                text: "Bring a raincoat and check in online.".into(),
                tool_calls: 1,
                proposals: Vec::new(),
            })
        }
    }

    const RULE: &str = r#"
name = "flight.prep"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"
[evidence]
recall_tags = ["dom:travel"]
[policy]
mode = "suggest"
[action]
type = "agent_run"
goal = "Prepare a brief for {{title}}"
tools = ["memory_recall"]
notify_title = "Upcoming flight: {{title}}"
"#;

    const MEMORY_RULE: &str = r#"
name = "memory.watch"
[trigger]
kind = "memory_changed"
tags = ["dom:travel"]
[policy]
mode = "notify"
[action]
type = "notify"
title = "New travel memory"
body = "{{summary}}"
"#;

    struct TestRig {
        state: Arc<AppState>,
        memory: Arc<FakeMemory>,
        notifier: Arc<RecordingNotifier>,
        shutdown_rx: watch::Receiver<bool>,
        rules_dir: tempfile::TempDir,
    }

    async fn test_rig(secret: Option<&str>, include_memory_rule: bool) -> TestRig {
        let memory = Arc::new(FakeMemory::new());
        let memory_trait: Arc<dyn Memory> = memory.clone();
        memory
            .retain(
                mimir_memory::RetainDoc::new("mimir:test:travel")
                    .tag("dom:travel")
                    .text("For the flight to Auckland Airport, the user prefers aisle seats"),
            )
            .await
            .unwrap();
        let ledger = Ledger::open_in_memory().await.unwrap();
        let mut rules = vec![RuleSet::parse_rule(RULE).unwrap()];
        if include_memory_rule {
            rules.push(RuleSet::parse_rule(MEMORY_RULE).unwrap());
        }
        let rules = RuleSet::new(rules).unwrap();
        let notifier = Arc::new(RecordingNotifier::new());
        let deliverer = Arc::new(mimir_agency::NotifyOnly(notifier.clone()));
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::parse_utc("2026-12-19T12:00:00Z"));
        let engine = Arc::new(AgencyEngine::new(
            memory_trait.clone(),
            ledger,
            rules,
            Arc::new(FakeAgent),
            deliverer,
            clock,
        ));
        let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<Trigger>();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let worker_engine = Arc::clone(&engine);
        tokio::spawn(async move {
            while let Some(trigger) = trigger_rx.recv().await {
                let _ = worker_engine.process_trigger(&trigger).await;
            }
        });
        let rules_dir = tempfile::tempdir().unwrap();
        let config = Config {
            daemon: mimir_core::config::DaemonConfig {
                listen: "127.0.0.1:0".into(),
                webhook_secret: secret.map(str::to_string),
                ..Default::default()
            },
            paths: mimir_core::config::PathsConfig {
                rules_dir: Some(rules_dir.path().to_path_buf()),
                ..Default::default()
            },
            ..Default::default()
        };
        let state = Arc::new(AppState {
            engine,
            config: Arc::new(config),
            memory: memory_trait,
            trigger_tx,
            shutdown_tx,
        });
        TestRig {
            state,
            memory,
            notifier,
            shutdown_rx,
            rules_dir,
        }
    }

    fn flight_trigger() -> Trigger {
        Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:test-flight",
            chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            vec!["src:calendar".into(), "kind:flight".into()],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T17:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: Some("mimir:calendar:default:uid-1".into()),
            }),
        )
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let request = match body {
            Some(value) => builder
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&value).unwrap()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn wait_for<F, Fut>(mut check: F) -> bool
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..50 {
            if check().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn status_reports_rules_and_pending_count() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        let (status, body) = call(&app, "GET", "/status", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["rules"], 1);
        assert_eq!(body["pending_approvals"], 0);
    }

    #[tokio::test]
    async fn trigger_is_processed_into_an_inbox_item_and_approved() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);

        let (status, body) = call(
            &app,
            "POST",
            "/trigger",
            Some(serde_json::to_value(flight_trigger()).unwrap()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["submitted"], true);

        let inbox_ready = wait_for(|| async {
            let (_, body) = call(&app, "GET", "/inbox", None, &[]).await;
            body["approvals"]
                .as_array()
                .map(|a| a.len() == 1)
                .unwrap_or(false)
        })
        .await;
        assert!(inbox_ready, "approval should appear in the inbox");

        let (_, inbox) = call(&app, "GET", "/inbox", None, &[]).await;
        let approval = &inbox["approvals"][0];
        let id = approval["id"].as_str().unwrap().to_string();
        assert_eq!(approval["title"], "Upcoming flight: Flight NZ123");
        assert_eq!(approval["body"], "Bring a raincoat and check in online.");

        let (status, body) = call(&app, "POST", &format!("/approve/{id}"), None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["approval"]["status"], "executed");
        assert_eq!(rig.notifier.sent().len(), 1);
        assert_eq!(rig.notifier.sent()[0].0, "Upcoming flight: Flight NZ123");

        // Feedback document was retained back into memory.
        let feedback_id = format!("mimir:feedback:{id}");
        assert!(rig.memory.document(&feedback_id).is_some());

        // Approving again is a conflict.
        let (status, _) = call(&app, "POST", &format!("/approve/{id}"), None, &[]).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Decision audit log has the suggested decision with evidence.
        let (status, body) = call(&app, "GET", "/decisions?limit=5", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let decisions = body["decisions"].as_array().unwrap();
        assert_eq!(decisions[0]["outcome"], "suggested");
        assert!(!decisions[0]["evidence"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reject_marks_rejected_and_unknown_ids_are_404() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        call(
            &app,
            "POST",
            "/trigger",
            Some(serde_json::to_value(flight_trigger()).unwrap()),
            &[],
        )
        .await;
        assert!(
            wait_for(|| async {
                let (_, body) = call(&app, "GET", "/inbox", None, &[]).await;
                body["approvals"]
                    .as_array()
                    .map(|a| a.len() == 1)
                    .unwrap_or(false)
            })
            .await
        );
        let (_, inbox) = call(&app, "GET", "/inbox", None, &[]).await;
        let id = inbox["approvals"][0]["id"].as_str().unwrap().to_string();

        let (status, body) = call(&app, "POST", &format!("/reject/{id}"), None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["approval"]["status"], "rejected");
        assert!(rig.notifier.sent().is_empty());

        let (status, _) = call(&app, "POST", "/approve/does-not-exist", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "POST", "/reject/does-not-exist", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn calendar_ingest_retains_documents_and_skips_cancelled() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        let mut event = mimir_agency::CalendarEvent {
            id: "calendar:default:uid-9".into(),
            account: "default".into(),
            source: "calendar:default".into(),
            key: "uid-9".into(),
            href: Some("/cal/e9.ics".into()),
            uid: Some("uid-9".into()),
            title: "Flight NZ123".into(),
            starts_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T17:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            ends_at: None,
            location: Some("Auckland Airport".into()),
            description: None,
            status: Some("CONFIRMED".into()),
            recurrence_rule: None,
            timezone: None,
            exdates: vec![],
            overrides: vec![],
            attendees: vec![],
            organizer: None,
            event_kind: mimir_agency::EventKind::Flight,
            document_id: "mimir:calendar:default:uid-9".into(),
        };
        let mut cancelled = event.clone();
        cancelled.id = "calendar:default:uid-10".into();
        cancelled.uid = Some("uid-10".into());
        cancelled.status = Some("CANCELLED".into());
        cancelled.document_id = "mimir:calendar:default:uid-10".into();

        let (status, body) = call(
            &app,
            "POST",
            "/ingest/calendar",
            Some(json!({"events": [event.clone(), cancelled]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["stored"], 1);
        assert_eq!(body["cancelled"], 1);
        assert_eq!(body["deleted"], 0);
        assert!(
            rig.memory
                .document("mimir:calendar:default:uid-9")
                .is_some()
        );
        assert!(
            rig.memory
                .document("mimir:calendar:default:uid-10")
                .is_none()
        );

        let (status, body) = call(&app, "GET", "/events", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["events"].as_array().unwrap().len(), 1);
        event.status = None;
        assert_eq!(body["events"][0]["title"], event.title);
        assert_eq!(body["events"][0]["href"], "/cal/e9.ics");

        // A cancelled update removes the stored record and its memory doc.
        let (status, body) = call(
            &app,
            "POST",
            "/ingest/calendar",
            Some(json!({"events": [{
                "id": "calendar:default:uid-9",
                "account": "default",
                "source": "calendar:default",
                "key": "uid-9",
                "uid": "uid-9",
                "title": "Flight NZ123",
                "starts_at": "2026-12-19T17:00:00Z",
                "status": "CANCELLED",
                "event_kind": "flight",
                "document_id": "mimir:calendar:default:uid-9"
            }]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["stored"], 0);
        assert_eq!(body["cancelled"], 1);
        assert!(
            rig.memory
                .document("mimir:calendar:default:uid-9")
                .is_none()
        );
        let (_, body) = call(&app, "GET", "/events", None, &[]).await;
        assert!(body["events"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn calendar_ingest_propagates_server_deletions() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        let event = json!({
            "id": "calendar:default:uid-9",
            "account": "default",
            "source": "calendar:default",
            "key": "uid-9",
            "href": "/cal/e9.ics",
            "uid": "uid-9",
            "title": "Flight NZ123",
            "starts_at": "2026-12-19T17:00:00Z",
            "status": "CONFIRMED",
            "event_kind": "flight",
            "document_id": "mimir:calendar:default:uid-9"
        });
        let (status, _) = call(
            &app,
            "POST",
            "/ingest/calendar",
            Some(json!({"events": [event]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            rig.memory
                .document("mimir:calendar:default:uid-9")
                .is_some()
        );

        // A deletion for another account does nothing.
        let (status, body) = call(
            &app,
            "POST",
            "/ingest/calendar",
            Some(json!({"deleted": [{"account": "work", "href": "/cal/e9.ics"}]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], 0);
        let (_, body) = call(&app, "GET", "/events", None, &[]).await;
        assert_eq!(body["events"].as_array().unwrap().len(), 1);

        // The matching account deletes the ledger row and memory document.
        let (status, body) = call(
            &app,
            "POST",
            "/ingest/calendar",
            Some(json!({"deleted": [{"account": "default", "href": "/cal/e9.ics"}]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], 1);
        assert!(
            rig.memory
                .document("mimir:calendar:default:uid-9")
                .is_none()
        );
        let (_, body) = call(&app, "GET", "/events", None, &[]).await;
        assert!(body["events"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hindsight_webhook_ignores_other_banks() {
        let rig = test_rig(Some("s3cret"), true).await;
        let app = router(rig.state);
        let payload = br#"{
            "event_id": "evt-other",
            "event": "retain.completed",
            "bank_id": "someone-else",
            "data": {"tags": ["dom:travel"]}
        }"#;
        let signature = mimir_agency::webhook::sign_v1("s3cret", payload);
        let request = Request::builder()
            .method("POST")
            .uri("/hooks/hindsight")
            .header("x-hindsight-signature", signature)
            .body(Body::from(payload.to_vec()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ignored"], true);
    }

    #[tokio::test]
    async fn hindsight_webhook_verifies_signature_and_dedupes() {
        let rig = test_rig(Some("s3cret"), true).await;
        let app = router(rig.state);
        let payload = br#"{
            "event_id": "evt-1",
            "event": "retain.completed",
            "bank_id": "devansh",
            "operation_id": "op-1",
            "status": "completed",
            "data": {"document_id": "mimir:session:1", "tags": ["dom:travel"], "memory_unit_count": 2}
        }"#;
        let signature = mimir_agency::webhook::sign_v1("s3cret", payload);

        // No signature -> 401.
        let request = Request::builder()
            .method("POST")
            .uri("/hooks/hindsight")
            .body(Body::from(payload.to_vec()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Wrong signature -> 401.
        let request = Request::builder()
            .method("POST")
            .uri("/hooks/hindsight")
            .header("x-hindsight-signature", "sha256=deadbeef")
            .body(Body::from(payload.to_vec()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Valid signature -> 200 and processed.
        let send = |sig: String| {
            let app = app.clone();
            async move {
                let request = Request::builder()
                    .method("POST")
                    .uri("/hooks/hindsight")
                    .header("x-hindsight-signature", sig)
                    .body(Body::from(payload.to_vec()))
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let (status, body) = send(signature.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["duplicate"], false);

        // Retry with the same event id -> duplicate, no second trigger.
        let (status, body) = send(signature).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["duplicate"], true);

        // The subscribed memory rule auto-notified.
        assert!(wait_for(|| async { !rig.notifier.sent().is_empty() }).await);
        assert_eq!(rig.notifier.sent()[0].0, "New travel memory");
    }

    #[tokio::test]
    async fn webhook_without_secret_accepts_local_requests() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        let payload = br#"{"event_id":"evt-2","event":"consolidation.completed","bank_id":"devansh","operation_id":"op-2","status":"completed","data":{"observations_created":1}}"#;
        let request = Request::builder()
            .method("POST")
            .uri("/hooks/hindsight")
            .body(Body::from(payload.to_vec()))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn reload_loads_new_rules_from_the_rules_dir() {
        let rig = test_rig(None, false).await;
        std::fs::write(rig.rules_dir.path().join("flight_prep.toml"), RULE).unwrap();
        std::fs::write(rig.rules_dir.path().join("memory_watch.toml"), MEMORY_RULE).unwrap();
        let app = router(rig.state);
        let (status, body) = call(&app, "POST", "/reload", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["rules"], 2);
        let (status, status_body) = call(&app, "GET", "/status", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(status_body["rules"], 2);
    }

    #[tokio::test]
    async fn shutdown_request_signals_the_daemon() {
        let rig = test_rig(None, false).await;
        let mut shutdown_rx = rig.shutdown_rx.clone();
        let app = router(rig.state);
        let (status, body) = call(&app, "POST", "/shutdown", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["shutting_down"], true);
        shutdown_rx.changed().await.unwrap();
        assert!(*shutdown_rx.borrow());
    }

    #[tokio::test]
    async fn inbox_all_lists_decided_approvals() {
        let rig = test_rig(None, false).await;
        let app = router(rig.state);
        call(
            &app,
            "POST",
            "/trigger",
            Some(serde_json::to_value(flight_trigger()).unwrap()),
            &[],
        )
        .await;
        assert!(
            wait_for(|| async {
                let (_, body) = call(&app, "GET", "/inbox", None, &[]).await;
                body["approvals"]
                    .as_array()
                    .map(|a| a.len() == 1)
                    .unwrap_or(false)
            })
            .await
        );
        let (_, inbox) = call(&app, "GET", "/inbox", None, &[]).await;
        let id = inbox["approvals"][0]["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/reject/{id}"), None, &[]).await;
        let (_, pending) = call(&app, "GET", "/inbox", None, &[]).await;
        assert!(pending["approvals"].as_array().unwrap().is_empty());
        let (_, all) = call(&app, "GET", "/inbox?all=true&limit=5", None, &[]).await;
        assert_eq!(all["approvals"].as_array().unwrap().len(), 1);
        assert_eq!(all["approvals"][0]["status"], "rejected");
    }
}
