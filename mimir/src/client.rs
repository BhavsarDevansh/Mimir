//! HTTP client for talking to the running daemon.

use mimir_agency::{Approval, CalendarDeletion, CalendarEvent, DecisionRecord, Trigger};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Errors returned by the daemon client.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The daemon could not be reached.
    #[error(
        "cannot reach the Mimir daemon at {base_url}: {source}. Is it running? Try `mimir start`."
    )]
    Unreachable {
        /// The URL that failed.
        base_url: String,
        /// Underlying transport error.
        #[source]
        source: reqwest::Error,
    },
    /// The daemon answered with an error status.
    #[error("daemon returned HTTP {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Error message from the daemon.
        message: String,
    },
    /// The daemon answered with a body that could not be read.
    #[error("invalid daemon response: {0}")]
    Decode(String),
}

/// A typed client for the daemon's loopback API.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    http: reqwest::Client,
    base_url: String,
}

impl DaemonClient {
    /// Build a client for the given listen address (e.g. `127.0.0.1:7777`).
    pub fn new(listen: &str) -> Result<Self, ClientError> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| ClientError::Decode(e.to_string()))?;
        Ok(Self {
            http,
            base_url: format!("http://{}", listen.trim_end_matches('/')),
        })
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T, ClientError> {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.http.request(method, &url);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req
            .send()
            .await
            .map_err(|source| ClientError::Unreachable {
                base_url: self.base_url.clone(),
                source,
            })?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|source| ClientError::Unreachable {
                base_url: self.base_url.clone(),
                source,
            })?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(ClientError::Api {
                status: status.as_u16(),
                message,
            });
        }
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `GET /status` (raw JSON).
    pub async fn status(&self) -> Result<Value, ClientError> {
        self.request_json(reqwest::Method::GET, "/status", None)
            .await
    }

    /// `GET /status` as a liveness probe.
    pub async fn is_running(&self) -> bool {
        self.status().await.is_ok()
    }

    /// `POST /shutdown`.
    pub async fn shutdown(&self) -> Result<Value, ClientError> {
        self.request_json(reqwest::Method::POST, "/shutdown", None)
            .await
    }

    /// `GET /inbox`.
    pub async fn inbox(&self, all: bool, limit: u32) -> Result<Vec<Approval>, ClientError> {
        let path = if all {
            format!("/inbox?all=true&limit={limit}")
        } else {
            "/inbox".to_string()
        };
        let value: Value = self.request_json(reqwest::Method::GET, &path, None).await?;
        serde_json::from_value(value.get("approvals").cloned().unwrap_or(json!([])))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `POST /approve/{id}`.
    pub async fn approve(&self, id: &str) -> Result<Approval, ClientError> {
        let value: Value = self
            .request_json(reqwest::Method::POST, &format!("/approve/{id}"), None)
            .await?;
        serde_json::from_value(value.get("approval").cloned().unwrap_or(Value::Null))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `POST /reject/{id}`.
    pub async fn reject(&self, id: &str) -> Result<Approval, ClientError> {
        let value: Value = self
            .request_json(reqwest::Method::POST, &format!("/reject/{id}"), None)
            .await?;
        serde_json::from_value(value.get("approval").cloned().unwrap_or(Value::Null))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `POST /retry/{id}` — retry a failed approval's delivery.
    pub async fn retry(&self, id: &str) -> Result<Approval, ClientError> {
        let value: Value = self
            .request_json(reqwest::Method::POST, &format!("/retry/{id}"), None)
            .await?;
        serde_json::from_value(value.get("approval").cloned().unwrap_or(Value::Null))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `POST /ingest/calendar`: upsert events and propagate deletions.
    pub async fn ingest_calendar(
        &self,
        events: &[CalendarEvent],
        deleted: &[CalendarDeletion],
    ) -> Result<Value, ClientError> {
        self.request_json(
            reqwest::Method::POST,
            "/ingest/calendar",
            Some(json!({ "events": events, "deleted": deleted })),
        )
        .await
    }

    /// `GET /events`.
    pub async fn events(&self) -> Result<Vec<CalendarEvent>, ClientError> {
        let value: Value = self
            .request_json(reqwest::Method::GET, "/events", None)
            .await?;
        serde_json::from_value(value.get("events").cloned().unwrap_or(json!([])))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `GET /decisions?limit=N`.
    pub async fn decisions(&self, limit: u32) -> Result<Vec<DecisionRecord>, ClientError> {
        let value: Value = self
            .request_json(
                reqwest::Method::GET,
                &format!("/decisions?limit={limit}"),
                None,
            )
            .await?;
        serde_json::from_value(value.get("decisions").cloned().unwrap_or(json!([])))
            .map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// `POST /reload` — reload rules from the rules directory.
    pub async fn reload(&self) -> Result<Value, ClientError> {
        self.request_json(reqwest::Method::POST, "/reload", None)
            .await
    }

    /// `POST /trigger`.
    pub async fn trigger(&self, trigger: &Trigger) -> Result<Value, ClientError> {
        self.request_json(
            reqwest::Method::POST,
            "/trigger",
            Some(serde_json::to_value(trigger).unwrap_or(Value::Null)),
        )
        .await
    }
}
