//! Hindsight HTTP adapter.
//!
//! Speaks the Hindsight 1.2 REST API (`/v1/default/banks/{bank}/...`) and
//! translates to and from Mimir's own types. This is the only module that
//! knows Hindsight's wire format.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::memory::Memory;
use crate::types::{
    Budget, Evidence, MemoryError, MentalModel, RecallQuery, ReflectQuery, Reflection, RetainDoc,
    RetainReceipt,
};

/// Connection settings for a Hindsight bank.
#[derive(Debug, Clone, PartialEq)]
pub struct HindsightConfig {
    /// Base URL of the Hindsight API, e.g. `http://127.0.0.1:8888`.
    pub base_url: String,
    /// Bank id, e.g. `devansh`.
    pub bank: String,
    /// Optional bearer token (Hindsight deployments with API auth).
    pub api_key: Option<String>,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
}

impl HindsightConfig {
    /// Create a configuration with the default 120-second timeout.
    pub fn new(base_url: impl Into<String>, bank: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            bank: bank.into(),
            api_key: None,
            timeout_secs: 120,
        }
    }
}

/// Shared HTTP plumbing for the Hindsight API (used by the memory adapter
/// and the admin helpers).
pub(crate) struct ApiClient {
    pub(crate) http: reqwest::Client,
    pub(crate) base_url: String,
    pub(crate) bank: String,
    pub(crate) api_key: Option<String>,
}

impl ApiClient {
    pub(crate) fn new(config: &HindsightConfig) -> Result<Self, MemoryError> {
        if config.base_url.trim().is_empty() {
            return Err(MemoryError::Invalid("hindsight base_url is empty".into()));
        }
        if config.bank.trim().is_empty() {
            return Err(MemoryError::Invalid("hindsight bank is empty".into()));
        }
        if config.bank.chars().any(char::is_whitespace) {
            return Err(MemoryError::Invalid(format!(
                "hindsight bank `{}` contains whitespace",
                config.bank
            )));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .build()
            .map_err(|e| MemoryError::Http(format!("HTTP client build failed: {e}")))?;
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            bank: config.bank.clone(),
            api_key: config.api_key.clone(),
        })
    }

    pub(crate) fn bank_url(&self, suffix: &str) -> String {
        format!("{}/v1/default/banks/{}{suffix}", self.base_url, self.bank)
    }

    pub(crate) fn root_url(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.base_url)
    }

    pub(crate) fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let builder = self.http.request(method, url);
        match &self.api_key {
            Some(key) if !key.is_empty() => builder.bearer_auth(key),
            _ => builder,
        }
    }

    /// Send a request expecting any success status, discarding the body.
    pub(crate) async fn send_ok(&self, req: reqwest::RequestBuilder) -> Result<(), MemoryError> {
        let resp = req
            .send()
            .await
            .map_err(|e| MemoryError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MemoryError::Backend {
                status: status.as_u16(),
                body: truncate(&body, 400),
            });
        }
        Ok(())
    }

    pub(crate) async fn send_json(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<Value, MemoryError> {
        let resp = req
            .send()
            .await
            .map_err(|e| MemoryError::Http(e.to_string()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| MemoryError::Http(format!("reading response body failed: {e}")))?;
        if !status.is_success() {
            return Err(MemoryError::Backend {
                status: status.as_u16(),
                body: truncate(&body, 400),
            });
        }
        serde_json::from_str(&body)
            .map_err(|e| MemoryError::Unexpected(format!("invalid JSON response: {e}")))
    }
}

/// A [`Memory`] backed by the Hindsight HTTP API.
pub struct HindsightMemory {
    api: ApiClient,
}

impl std::fmt::Debug for HindsightMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HindsightMemory")
            .field("base_url", &self.api.base_url)
            .field("bank", &self.api.bank)
            .field("api_key", &self.api.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

impl HindsightMemory {
    /// Build an adapter from its configuration.
    pub fn new(config: HindsightConfig) -> Result<Self, MemoryError> {
        Ok(Self {
            api: ApiClient::new(&config)?,
        })
    }
}

/// Characters left unescaped in a document-id path segment: unreserved
/// characters plus `:` (legal in a path segment and present in every Mimir
/// document id). `/`, `%`, `?`, `#`, whitespace and non-ASCII are escaped.
const DOCUMENT_ID_ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b':');

fn encode_document_id(document_id: &str) -> String {
    percent_encoding::utf8_percent_encode(document_id, DOCUMENT_ID_ESCAPE).to_string()
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn serialize_item(doc: &RetainDoc, item: &crate::types::RetainItem) -> Value {
    let mut tags = item.tags.clone();
    for tag in &doc.tags {
        if !tags.contains(tag) {
            tags.push(tag.clone());
        }
    }
    let mut obj = serde_json::Map::new();
    obj.insert("content".into(), json!(item.content));
    obj.insert("document_id".into(), json!(doc.document_id));
    if let Some(context) = &item.context {
        obj.insert("context".into(), json!(context));
    }
    if let Some(timestamp) = item.timestamp {
        obj.insert("timestamp".into(), json!(timestamp.to_rfc3339()));
    }
    if !tags.is_empty() {
        obj.insert("tags".into(), json!(tags));
    }
    if !item.metadata.is_empty() {
        obj.insert("metadata".into(), json!(item.metadata));
    }
    if !item.entities.is_empty() {
        obj.insert("entities".into(), json!(item.entities));
    }
    Value::Object(obj)
}

// ---------------------------------------------------------------------------
// Wire response shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RetainResponse {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    items_count: usize,
    #[serde(default, rename = "async")]
    accepted_async: bool,
    #[serde(default)]
    operation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecallResponse {
    #[serde(default)]
    results: Vec<RawRecallResult>,
}

#[derive(Debug, Deserialize)]
struct RawRecallResult {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default, rename = "type")]
    fact_type: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    document_id: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    mentioned_at: Option<String>,
    #[serde(default)]
    scores: Option<RawScores>,
}

#[derive(Debug, Deserialize)]
struct RawScores {
    #[serde(default, rename = "final")]
    final_score: f64,
}

#[derive(Debug, Deserialize)]
struct ReflectResponse {
    #[serde(default)]
    text: String,
    #[serde(default)]
    based_on: Option<ReflectBasedOn>,
    #[serde(default)]
    structured_output: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ReflectBasedOn {
    #[serde(default)]
    memories: Vec<RawRecallResult>,
}

#[derive(Debug, Deserialize)]
struct RawMentalModel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    last_refreshed_at: Option<String>,
}

fn raw_to_evidence(raw: RawRecallResult) -> Evidence {
    Evidence {
        id: raw.id,
        text: raw.text,
        fact_type: raw.fact_type,
        context: raw.context,
        document_id: raw.document_id,
        tags: raw.tags.unwrap_or_default(),
        score: raw.scores.map(|s| s.final_score),
        mentioned_at: raw.mentioned_at,
    }
}

#[async_trait]
impl Memory for HindsightMemory {
    async fn retain(&self, doc: RetainDoc) -> Result<RetainReceipt, MemoryError> {
        doc.validate()?;
        if doc.items.len() > 1 && !doc.wait {
            return Err(MemoryError::Invalid(format!(
                "document `{}` has {} items but wait=false; Hindsight only folds several items into one document in a synchronous retain (wait=true)",
                doc.document_id,
                doc.items.len()
            )));
        }
        let document_id = doc.document_id.clone();
        let items: Vec<Value> = doc
            .items
            .iter()
            .map(|item| serialize_item(&doc, item))
            .collect();
        let body = json!({
            "items": items,
            "async": !doc.wait,
        });
        let req = self
            .api
            .request(reqwest::Method::POST, &self.api.bank_url("/memories"))
            .json(&body);
        let value = self.api.send_json(req).await?;
        let parsed: RetainResponse = serde_json::from_value(value)
            .map_err(|e| MemoryError::Unexpected(format!("invalid retain response: {e}")))?;
        if !parsed.success {
            return Err(MemoryError::Backend {
                status: 200,
                body: "retain reported success=false".into(),
            });
        }
        Ok(RetainReceipt {
            document_id,
            operation_id: parsed.operation_id,
            items_count: parsed.items_count,
            accepted_async: parsed.accepted_async,
        })
    }

    async fn recall(&self, query: RecallQuery) -> Result<Vec<Evidence>, MemoryError> {
        let mut body = serde_json::Map::new();
        body.insert("query".into(), json!(query.query));
        if !query.types.is_empty() {
            let types: Vec<&str> = query.types.iter().map(|t| t.as_str()).collect();
            body.insert("types".into(), json!(types));
        }
        if !query.tags.is_empty() {
            body.insert("tags".into(), json!(query.tags));
            body.insert("tags_match".into(), json!(query.tags_match.as_str()));
        }
        if let Some(max_tokens) = query.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(budget) = query.budget {
            body.insert("budget".into(), json!(budget.as_str()));
        }
        if let Some(ts) = query.query_timestamp {
            body.insert("query_timestamp".into(), json!(ts.to_rfc3339()));
        }
        if let Some(prefer) = query.prefer_observations {
            body.insert("prefer_observations".into(), json!(prefer));
        }
        let req = self
            .api
            .request(
                reqwest::Method::POST,
                &self.api.bank_url("/memories/recall"),
            )
            .json(&Value::Object(body));
        let value = self.api.send_json(req).await?;
        let parsed: RecallResponse = serde_json::from_value(value)
            .map_err(|e| MemoryError::Unexpected(format!("invalid recall response: {e}")))?;
        Ok(parsed.results.into_iter().map(raw_to_evidence).collect())
    }

    async fn reflect(&self, query: ReflectQuery) -> Result<Reflection, MemoryError> {
        let mut body = serde_json::Map::new();
        body.insert("query".into(), json!(query.query));
        if !query.tags.is_empty() {
            body.insert("tags".into(), json!(query.tags));
            body.insert("tags_match".into(), json!(query.tags_match.as_str()));
        }
        if let Some(budget) = query.budget {
            body.insert("budget".into(), json!(budget.as_str()));
        }
        if let Some(max_tokens) = query.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(schema) = query.response_schema {
            body.insert("response_schema".into(), schema);
        }
        if query.include_facts {
            body.insert("include".into(), json!({ "facts": {} }));
        }
        let req = self
            .api
            .request(reqwest::Method::POST, &self.api.bank_url("/reflect"))
            .json(&Value::Object(body));
        let value = self.api.send_json(req).await?;
        let parsed: ReflectResponse = serde_json::from_value(value)
            .map_err(|e| MemoryError::Unexpected(format!("invalid reflect response: {e}")))?;
        let evidence = parsed
            .based_on
            .map(|b| b.memories.into_iter().map(raw_to_evidence).collect())
            .unwrap_or_default();
        Ok(Reflection {
            text: parsed.text,
            structured: parsed.structured_output,
            evidence,
        })
    }

    async fn mental_model(&self, id: &str) -> Result<Option<MentalModel>, MemoryError> {
        let url = self.api.bank_url(&format!("/mental-models/{id}"));
        let resp = self
            .api
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .map_err(|e| MemoryError::Http(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| MemoryError::Http(format!("reading response body failed: {e}")))?;
        if !status.is_success() {
            return Err(MemoryError::Backend {
                status: status.as_u16(),
                body: truncate(&body, 400),
            });
        }
        let raw: RawMentalModel = serde_json::from_str(&body)
            .map_err(|e| MemoryError::Unexpected(format!("invalid mental-model response: {e}")))?;
        Ok(Some(MentalModel {
            id: if raw.id.is_empty() {
                id.to_string()
            } else {
                raw.id
            },
            name: raw.name,
            content: raw.content,
            last_refreshed_at: raw.last_refreshed_at,
        }))
    }

    async fn delete_document(&self, document_id: &str) -> Result<(), MemoryError> {
        if document_id.trim().is_empty() {
            return Err(MemoryError::Invalid("document_id is empty".into()));
        }
        let url = self
            .api
            .bank_url(&format!("/documents/{}", encode_document_id(document_id)));
        let resp = self
            .api
            .request(reqwest::Method::DELETE, &url)
            .send()
            .await
            .map_err(|e| MemoryError::Http(e.to_string()))?;
        let status = resp.status();
        // A missing document means the desired state already holds.
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        Err(MemoryError::Backend {
            status: status.as_u16(),
            body: truncate(&body, 400),
        })
    }
}

/// Convenience: a `Budget` parsed from a lowercase config string.
pub fn parse_budget(value: &str) -> Option<Budget> {
    match value.trim().to_ascii_lowercase().as_str() {
        "low" => Some(Budget::Low),
        "mid" => Some(Budget::Mid),
        "high" => Some(Budget::High),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TagMatch;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn adapter(server: &MockServer) -> HindsightMemory {
        HindsightMemory::new(HindsightConfig::new(server.uri(), "devansh")).unwrap()
    }

    #[test]
    fn new_rejects_empty_bank() {
        let err =
            HindsightMemory::new(HindsightConfig::new("http://localhost:8888", " ")).unwrap_err();
        assert!(matches!(err, MemoryError::Invalid(_)));
    }

    #[tokio::test]
    async fn retain_posts_items_with_document_id_and_merged_tags() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/memories"))
            .and(body_partial_json(json!({
                "items": [{
                    "content": "Flight NZ123 departs Monday",
                    "document_id": "mimir:calendar:event-1",
                    "context": "calendar event",
                    "tags": ["kind:flight", "src:calendar"],
                }],
                "async": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "bank_id": "devansh",
                "items_count": 1,
                "async": true,
                "operation_id": "op-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mem = adapter(&server);
        let doc = RetainDoc::new("mimir:calendar:event-1")
            .tag("src:calendar")
            .item(
                crate::types::RetainItem::new("Flight NZ123 departs Monday")
                    .with_context("calendar event")
                    .with_tag("kind:flight"),
            );
        let receipt = mem.retain(doc).await.unwrap();
        assert_eq!(receipt.document_id, "mimir:calendar:event-1");
        assert_eq!(receipt.operation_id.as_deref(), Some("op-1"));
        assert_eq!(receipt.items_count, 1);
        assert!(receipt.accepted_async);
    }

    #[tokio::test]
    async fn retain_rejects_multi_item_async_documents_before_calling_hindsight() {
        let server = MockServer::start().await;
        let mem = adapter(&server);
        let doc = RetainDoc::new("mimir:chat:session-1")
            .item(crate::types::RetainItem::new("first"))
            .item(crate::types::RetainItem::new("second"));
        let err = mem.retain(doc).await.unwrap_err();
        assert!(matches!(err, MemoryError::Invalid(_)), "{err:?}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "must not call Hindsight with a duplicate-document_id batch"
        );
    }

    #[tokio::test]
    async fn retain_wait_sends_async_false() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/memories"))
            .and(body_partial_json(json!({"async": false})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true, "bank_id": "devansh", "items_count": 1, "async": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mem = adapter(&server);
        mem.retain(RetainDoc::new("mimir:test:1").text("hello").wait(true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retain_maps_backend_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/memories"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let mem = adapter(&server);
        let err = mem
            .retain(RetainDoc::new("mimir:test:1").text("hello"))
            .await
            .unwrap_err();
        match err {
            MemoryError::Backend { status, body } => {
                assert_eq!(status, 500);
                assert!(body.contains("boom"));
            }
            other => panic!("expected backend error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn retain_rejects_invalid_document_before_network() {
        let mem =
            HindsightMemory::new(HindsightConfig::new("http://127.0.0.1:1", "devansh")).unwrap();
        let err = mem
            .retain(RetainDoc::new("mimir:test:1"))
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::Invalid(_)));
    }

    #[tokio::test]
    async fn recall_serialises_filters_and_maps_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/memories/recall"))
            .and(header("authorization", "Bearer secret"))
            .and(body_partial_json(json!({
                "query": "travel plans",
                "tags": ["dom:travel"],
                "tags_match": "any",
                "max_tokens": 512,
                "budget": "low"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "mem-1",
                    "text": "User prefers aisle seats",
                    "type": "observation",
                    "context": "travel",
                    "document_id": "mimir:session:1",
                    "tags": ["dom:travel"],
                    "scores": { "final": 0.87 }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = HindsightConfig::new(server.uri(), "devansh");
        cfg.api_key = Some("secret".into());
        let mem = HindsightMemory::new(cfg).unwrap();
        let results = mem
            .recall(
                RecallQuery::new("travel plans")
                    .with_tags(["dom:travel"])
                    .with_tag_match(TagMatch::Any)
                    .with_max_tokens(512)
                    .with_budget(Budget::Low),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "mem-1");
        assert_eq!(results[0].fact_type.as_deref(), Some("observation"));
        assert_eq!(results[0].document_id.as_deref(), Some("mimir:session:1"));
        assert_eq!(results[0].score, Some(0.87));
    }

    #[tokio::test]
    async fn reflect_returns_text_and_based_on_evidence() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/reflect"))
            .and(body_partial_json(json!({
                "query": "What do I know about the trip?",
                "include": { "facts": {} }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "text": "You are flying to Wellington on Monday.",
                "based_on": { "memories": [{
                    "id": "mem-2",
                    "text": "Flight NZ123 to Wellington on Monday",
                    "type": "world"
                }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mem = adapter(&server);
        let reflection = mem
            .reflect(ReflectQuery::new("What do I know about the trip?").include_facts())
            .await
            .unwrap();
        assert!(reflection.text.contains("Wellington"));
        assert_eq!(reflection.evidence.len(), 1);
        assert_eq!(reflection.evidence[0].id, "mem-2");
    }

    #[tokio::test]
    async fn mental_model_maps_404_to_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/default/banks/devansh/mental-models/preferences"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let mem = adapter(&server);
        assert!(mem.mental_model("preferences").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn mental_model_parses_content() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/default/banks/devansh/mental-models/preferences"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "preferences",
                "name": "Preferences",
                "content": "Prefers short briefs.",
                "last_refreshed_at": "2026-12-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let mem = adapter(&server);
        let model = mem.mental_model("preferences").await.unwrap().unwrap();
        assert_eq!(model.name, "Preferences");
        assert_eq!(model.content.as_deref(), Some("Prefers short briefs."));
    }

    #[tokio::test]
    async fn delete_document_calls_hindsight_and_escapes_the_id() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path(
                "/v1/default/banks/devansh/documents/mimir:calendar:default:a%2Fb",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
            .expect(1)
            .mount(&server)
            .await;
        let mem = adapter(&server);
        mem.delete_document("mimir:calendar:default:a/b")
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "DELETE");
    }

    #[tokio::test]
    async fn delete_document_treats_404_as_success() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/v1/default/banks/devansh/documents/mimir:test:gone"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let mem = adapter(&server);
        mem.delete_document("mimir:test:gone").await.unwrap();
    }

    #[tokio::test]
    async fn delete_document_maps_backend_errors() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/v1/default/banks/devansh/documents/mimir:test:1"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let mem = adapter(&server);
        let err = mem.delete_document("mimir:test:1").await.unwrap_err();
        assert!(
            matches!(err, MemoryError::Backend { status: 500, .. }),
            "{err:?}"
        );
    }
}
