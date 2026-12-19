//! Hindsight admin helpers: health probe and webhook management.
//!
//! Separate from [`Memory`](crate::Memory): the memory adapter is what the
//! agency layer uses at runtime, while these are operator actions exposed
//! through the CLI (`mimir hooks …`, `mimir doctor`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hindsight::{ApiClient, HindsightConfig};
use crate::types::MemoryError;

/// A webhook registered on the Hindsight bank.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookRegistration {
    /// Webhook id.
    pub id: String,
    /// Bank the webhook belongs to, if returned.
    #[serde(default)]
    pub bank_id: Option<String>,
    /// Callback URL deliveries are sent to.
    pub url: String,
    /// Event types subscribed.
    #[serde(default)]
    pub event_types: Vec<String>,
    /// Whether the webhook is enabled.
    #[serde(default)]
    pub enabled: bool,
}

/// Operator helpers over the Hindsight HTTP API.
pub struct HindsightAdmin {
    api: ApiClient,
}

impl std::fmt::Debug for HindsightAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HindsightAdmin")
            .field("base_url", &self.api.base_url)
            .field("bank", &self.api.bank)
            .finish()
    }
}

fn parse_registration(value: Value) -> Result<WebhookRegistration, MemoryError> {
    serde_json::from_value(value)
        .map_err(|e| MemoryError::Unexpected(format!("invalid webhook response: {e}")))
}

impl HindsightAdmin {
    /// Build admin helpers from the same configuration the memory adapter uses.
    pub fn new(config: HindsightConfig) -> Result<Self, MemoryError> {
        Ok(Self {
            api: ApiClient::new(&config)?,
        })
    }

    /// `GET /health` — verifies the API can reach its database.
    pub async fn health(&self) -> Result<(), MemoryError> {
        let req = self
            .api
            .request(reqwest::Method::GET, &self.api.root_url("/health"));
        self.api.send_ok(req).await
    }

    /// Register a webhook on the bank.
    pub async fn register_webhook(
        &self,
        url: &str,
        secret: Option<&str>,
        event_types: &[String],
    ) -> Result<WebhookRegistration, MemoryError> {
        let mut body = serde_json::Map::new();
        body.insert("url".into(), json!(url));
        if let Some(secret) = secret {
            body.insert("secret".into(), json!(secret));
        }
        if !event_types.is_empty() {
            body.insert("event_types".into(), json!(event_types));
        }
        body.insert("enabled".into(), json!(true));
        let req = self
            .api
            .request(reqwest::Method::POST, &self.api.bank_url("/webhooks"))
            .json(&Value::Object(body));
        let value = self.api.send_json(req).await?;
        parse_registration(value)
    }

    /// List the bank's registered webhooks.
    pub async fn list_webhooks(&self) -> Result<Vec<WebhookRegistration>, MemoryError> {
        let req = self
            .api
            .request(reqwest::Method::GET, &self.api.bank_url("/webhooks"));
        let value = self.api.send_json(req).await?;
        let items = value.get("items").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(items)
            .map_err(|e| MemoryError::Unexpected(format!("invalid webhook list: {e}")))
    }

    /// Delete a webhook by id.
    pub async fn delete_webhook(&self, id: &str) -> Result<(), MemoryError> {
        let req = self.api.request(
            reqwest::Method::DELETE,
            &self.api.bank_url(&format!("/webhooks/{id}")),
        );
        self.api.send_ok(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn admin(server: &MockServer) -> HindsightAdmin {
        HindsightAdmin::new(HindsightConfig::new(server.uri(), "devansh")).unwrap()
    }

    #[tokio::test]
    async fn health_checks_the_root_health_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "healthy"})))
            .expect(1)
            .mount(&server)
            .await;
        admin(&server).health().await.unwrap();
    }

    #[tokio::test]
    async fn health_reports_unhealthy_database_as_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(503).set_body_string("database down"))
            .mount(&server)
            .await;
        let err = admin(&server).health().await.unwrap_err();
        match err {
            MemoryError::Backend { status, body } => {
                assert_eq!(status, 503);
                assert!(body.contains("database down"));
            }
            other => panic!("expected backend error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn register_posts_url_secret_and_events() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/webhooks"))
            .and(body_partial_json(json!({
                "url": "http://127.0.0.1:7777/hooks/hindsight",
                "secret": "s3cret",
                "enabled": true,
                "event_types": ["retain.completed", "consolidation.completed"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "wh-1",
                "bank_id": "devansh",
                "url": "http://127.0.0.1:7777/hooks/hindsight",
                "event_types": ["retain.completed", "consolidation.completed"],
                "enabled": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let registration = admin(&server)
            .register_webhook(
                "http://127.0.0.1:7777/hooks/hindsight",
                Some("s3cret"),
                &["retain.completed".into(), "consolidation.completed".into()],
            )
            .await
            .unwrap();
        assert_eq!(registration.id, "wh-1");
        assert_eq!(registration.url, "http://127.0.0.1:7777/hooks/hindsight");
        assert!(registration.enabled);
    }

    #[tokio::test]
    async fn list_parses_items() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/default/banks/devansh/webhooks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "items": [{
                    "id": "wh-1",
                    "url": "http://127.0.0.1:7777/hooks/hindsight",
                    "event_types": ["retain.completed"],
                    "enabled": true
                }],
                "total": 1,
                "limit": 100,
                "offset": 0
            })))
            .mount(&server)
            .await;
        let hooks = admin(&server).list_webhooks().await.unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].id, "wh-1");
    }

    #[tokio::test]
    async fn delete_calls_the_item_route() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/v1/default/banks/devansh/webhooks/wh-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
            .expect(1)
            .mount(&server)
            .await;
        admin(&server).delete_webhook("wh-1").await.unwrap();
    }
}
