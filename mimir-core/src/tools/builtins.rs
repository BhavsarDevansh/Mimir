//! The builtin tools: time, weather, and the memory tools (recall, reflect,
//! remember, forget).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use mimir_memory::{Budget, Memory, RecallQuery, ReflectQuery, RetainDoc};
use serde_json::{Value, json};

use super::{Tool, ToolError, ToolRegistry, optional_str, optional_str_vec, required_str};

/// Tool name: recall evidence from memory.
pub const TOOL_MEMORY_RECALL: &str = "memory_recall";
/// Tool name: ask memory to synthesize an answer.
pub const TOOL_MEMORY_REFLECT: &str = "memory_reflect";
/// Tool name: retain a fact/document into memory.
pub const TOOL_MEMORY_REMEMBER: &str = "memory_remember";
/// Forget a memory document by id (opt-in tool).
pub const TOOL_MEMORY_FORGET: &str = "memory_forget";
/// Tool name: current UTC time.
pub const TOOL_GET_CURRENT_TIME: &str = "get_current_time";
/// Tool name: weather for a location.
pub const TOOL_GET_WEATHER: &str = "get_weather";

/// Document-id prefixes that Mimir itself owns; the model may not overwrite
/// them through `memory_remember` (calendar sync and feedback records manage
/// their own lifecycle).
const PROTECTED_DOCUMENT_PREFIXES: [&str; 2] = ["mimir:feedback:", "mimir:calendar:"];

fn no_args_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

/// Returns the current UTC time as an RFC 3339 string.
pub struct GetCurrentTimeTool;

#[async_trait]
impl Tool for GetCurrentTimeTool {
    fn name(&self) -> &str {
        TOOL_GET_CURRENT_TIME
    }

    fn description(&self) -> &str {
        "Return the current UTC date and time as an RFC 3339 timestamp."
    }

    fn parameters(&self) -> Value {
        no_args_schema()
    }

    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Ok(Utc::now().to_rfc3339())
    }
}

/// Fetches a one-line current weather summary from wttr.in.
pub struct GetWeatherTool {
    http: reqwest::Client,
}

impl GetWeatherTool {
    /// Build a weather tool with a 10-second HTTP timeout.
    pub fn new() -> Result<Self, ToolError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ToolError::Failed(format!("HTTP client build failed: {e}")))?;
        Ok(Self { http })
    }

    /// Build a weather tool over an existing HTTP client.
    pub fn with_http(http: reqwest::Client) -> Self {
        Self { http }
    }
}

fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[async_trait]
impl Tool for GetWeatherTool {
    fn name(&self) -> &str {
        TOOL_GET_WEATHER
    }

    fn description(&self) -> &str {
        "Get the current weather and forecast summary for a place (city, airport, address)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "location": { "type": "string", "description": "Place name, e.g. 'Wellington' or 'Auckland Airport'" }
            },
            "required": ["location"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let location = required_str(&args, "location")?;
        fetch_weather_summary(&self.http, &location).await
    }
}

/// Fetch a compact current-weather/forecast summary for `location` from
/// wttr.in (bounded to 300 characters).
pub async fn fetch_weather_summary(
    http: &reqwest::Client,
    location: &str,
) -> Result<String, ToolError> {
    let url = format!("https://wttr.in/{}?format=3", encode_path_segment(location));
    let resp = http
        .get(&url)
        .header(reqwest::header::USER_AGENT, "curl/8.0")
        .send()
        .await
        .map_err(|e| ToolError::Failed(format!("weather request failed: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| ToolError::Failed(format!("reading weather response failed: {e}")))?;
    if !status.is_success() {
        return Err(ToolError::Failed(format!(
            "weather service returned HTTP {status}"
        )));
    }
    let summary = body.trim();
    if summary.is_empty() {
        return Err(ToolError::Failed("weather service returned no data".into()));
    }
    Ok(summary.chars().take(300).collect())
}

/// Recall evidence from memory (tag-scoped, optional token budget).
pub struct MemoryRecallTool {
    memory: Arc<dyn Memory>,
}

impl MemoryRecallTool {
    /// Build the tool over the memory backend.
    pub fn new(memory: Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl Tool for MemoryRecallTool {
    fn name(&self) -> &str {
        TOOL_MEMORY_RECALL
    }

    fn description(&self) -> &str {
        "Search long-term memory for facts relevant to a query. Returns text snippets with their document ids. Optionally filter by tags (e.g. ['dom:travel'])."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Natural-language search query." },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional tag filter; results matching any tag are returned."
                },
                "max_tokens": { "type": "integer", "description": "Result budget (default 1200)." }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let query = required_str(&args, "query")?;
        let tags: Vec<String> = optional_str_vec(&args, "tags")
            .into_iter()
            .map(|t| normalize_tag(&t))
            .collect();
        let max_tokens = args
            .get("max_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        // Fast retrieval: the tool always uses the low budget. Hindsight's
        // reranker dominates latency, and letting the model ask for higher
        // budgets just made turns slower without better answers.
        let mut recall = RecallQuery::new(query.clone())
            .with_tags(tags)
            .with_budget(Budget::Low);
        if let Some(max) = max_tokens {
            recall = recall.with_max_tokens(max);
        }
        let results = self
            .memory
            .recall(recall)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        if results.is_empty() {
            return Ok("No matching memories.".to_string());
        }
        // Keep the list compact so more ranked facts survive the harness's
        // tool-output cap: shorter snippets, at most 25 results.
        const MAX_RESULTS: usize = 25;
        const MAX_SNIPPET_CHARS: usize = 280;
        let shown = results.len().min(MAX_RESULTS);
        let mut out = format!(
            "{} memories for \"{query}\"{}:\n",
            results.len(),
            if results.len() > shown {
                format!(" (showing top {shown})")
            } else {
                String::new()
            }
        );
        for (index, ev) in results.iter().take(MAX_RESULTS).enumerate() {
            let kind = ev.fact_type.as_deref().unwrap_or("memory");
            let doc = ev.document_id.as_deref().unwrap_or("-");
            let snippet: String = if ev.text.chars().count() > MAX_SNIPPET_CHARS {
                let mut s: String = ev.text.chars().take(MAX_SNIPPET_CHARS).collect();
                s.push('…');
                s
            } else {
                ev.text.clone()
            };
            out.push_str(&format!("{}. [{kind}] {snippet} (doc: {doc})\n", index + 1));
        }
        Ok(out)
    }
}

/// Ask memory to synthesize an answer over the bank.
pub struct MemoryReflectTool {
    memory: Arc<dyn Memory>,
}

impl MemoryReflectTool {
    /// Build the tool over the memory backend.
    pub fn new(memory: Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl Tool for MemoryReflectTool {
    fn name(&self) -> &str {
        TOOL_MEMORY_REFLECT
    }

    fn description(&self) -> &str {
        "Synthesize an answer across many memories using Hindsight's reflect agent. Slow — it can take tens of seconds to minutes — so prefer memory_recall unless the question genuinely needs synthesis across the user's history or preferences."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The question to answer from memory." },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional tag filter."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let query = required_str(&args, "query")?;
        let tags: Vec<String> = optional_str_vec(&args, "tags")
            .into_iter()
            .map(|t| normalize_tag(&t))
            .collect();
        let reflection = self
            .memory
            .reflect(
                ReflectQuery::new(query)
                    .with_tags(tags)
                    .with_budget(Budget::Low),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(reflection.text)
    }
}

/// Retain a new memory document.
pub struct MemoryRememberTool {
    memory: Arc<dyn Memory>,
}

impl MemoryRememberTool {
    /// Build the tool over the memory backend.
    pub fn new(memory: Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

fn normalize_tag(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect()
}

#[async_trait]
impl Tool for MemoryRememberTool {
    fn name(&self) -> &str {
        TOOL_MEMORY_REMEMBER
    }

    fn description(&self) -> &str {
        "Store a fact or preference in long-term memory. Write plain prose about the user or their world; never store bookkeeping."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "The fact to remember, in plain prose." },
                "context": { "type": "string", "description": "Short context explaining what this is." },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional namespaced tags, e.g. ['dom:travel']."
                },
                "document_id": { "type": "string", "description": "Optional stable document id (replaces an existing document with the same id; Mimir-managed ids such as mimir:calendar:… and mimir:feedback:… cannot be overwritten)." }
            },
            "required": ["content"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let content = required_str(&args, "content")?;
        let context = optional_str(&args, "context");
        let explicit_id = optional_str(&args, "document_id");
        if let Some(id) = &explicit_id {
            if PROTECTED_DOCUMENT_PREFIXES
                .iter()
                .any(|prefix| id.starts_with(prefix))
            {
                return Err(ToolError::InvalidArgs(format!(
                    "document_id `{id}` is managed by Mimir; choose a new document id"
                )));
            }
        }
        let document_id = explicit_id.unwrap_or_else(|| {
            mimir_memory::conventions::document_id("harness", &uuid::Uuid::new_v4().to_string())
        });
        let mut doc = RetainDoc::new(document_id.clone())
            .tag(mimir_memory::conventions::tag::SOURCE_MIMIR)
            .item({
                let mut item = mimir_memory::RetainItem::new(content);
                if let Some(context) = context {
                    item = item.with_context(context);
                }
                item
            });
        for tag in optional_str_vec(&args, "tags") {
            doc = doc.tag(normalize_tag(&tag));
        }
        self.memory
            .retain(doc)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(format!("Remembered (document {document_id})."))
    }
}

/// The default tool registry: time, weather, and the memory tools.
pub fn default_registry(memory: Arc<dyn Memory>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(GetCurrentTimeTool));
    if let Ok(weather) = GetWeatherTool::new() {
        registry.register(Arc::new(weather));
    }
    registry.register(Arc::new(MemoryRecallTool::new(Arc::clone(&memory))));
    registry.register(Arc::new(MemoryReflectTool::new(Arc::clone(&memory))));
    registry.register(Arc::new(MemoryRememberTool::new(Arc::clone(&memory))));
    registry.register(Arc::new(MemoryForgetTool::new(memory)));
    registry
}

/// Forget (delete) a memory document by id.
pub struct MemoryForgetTool {
    memory: Arc<dyn Memory>,
}

impl MemoryForgetTool {
    /// Build the tool over the memory backend.
    pub fn new(memory: Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl Tool for MemoryForgetTool {
    fn name(&self) -> &str {
        TOOL_MEMORY_FORGET
    }

    fn description(&self) -> &str {
        "Forget a memory document by its document id (deletes the document and everything derived from it). Use when the user asks to forget something or when a fact is superseded by a replacement document."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "document_id": { "type": "string", "description": "The document id to forget, e.g. mimir:calendar:default:uid-1." }
            },
            "required": ["document_id"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let document_id = required_str(&args, "document_id")?;
        if document_id.starts_with("mimir:feedback:") {
            return Err(ToolError::Failed(
                "refusing to forget feedback documents".into(),
            ));
        }
        self.memory
            .delete_document(&document_id)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(format!("Forgot document {document_id}."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_memory::FakeMemory;

    #[tokio::test]
    async fn time_tool_returns_rfc3339() {
        let out = GetCurrentTimeTool.call(json!({})).await.unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&out).is_ok());
    }

    #[tokio::test]
    async fn weather_tool_requires_location() {
        let tool = GetWeatherTool::with_http(reqwest::Client::new());
        let err = tool.call(json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn recall_tool_formats_results_and_handles_empty() {
        let mem = Arc::new(FakeMemory::new());
        mem.retain(
            RetainDoc::new("mimir:test:1")
                .tag("dom:travel")
                .text("User prefers aisle seats on flights"),
        )
        .await
        .unwrap();
        let tool = MemoryRecallTool::new(mem.clone());
        let out = tool
            .call(json!({"query": "aisle seats", "tags": ["dom:travel"]}))
            .await
            .unwrap();
        assert!(out.contains("aisle seats"));
        assert!(out.contains("(doc: mimir:test:1)"));
        let empty = tool.call(json!({"query": "zebra"})).await.unwrap();
        assert_eq!(empty, "No matching memories.");
    }

    #[tokio::test]
    async fn remember_tool_validates_and_retains() {
        let mem = Arc::new(FakeMemory::new());
        let tool = MemoryRememberTool::new(mem.clone());
        let out = tool
            .call(json!({
                "content": "User prefers morning briefs",
                "tags": ["dom:schedule"],
                "document_id": "mimir:harness:pref-1"
            }))
            .await
            .unwrap();
        assert!(out.contains("mimir:harness:pref-1"));
        let (tags, content) = mem.document("mimir:harness:pref-1").unwrap();
        assert_eq!(content, vec!["User prefers morning briefs"]);
        assert!(tags.contains(&"src:mimir".to_string()));
        assert!(tags.contains(&"dom:schedule".to_string()));
    }

    #[tokio::test]
    async fn remember_tool_rejects_empty_content() {
        let mem = Arc::new(FakeMemory::new());
        let tool = MemoryRememberTool::new(mem);
        let err = tool.call(json!({"content": "  "})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn remember_tool_refuses_to_overwrite_mimir_managed_documents() {
        let mem = Arc::new(FakeMemory::new());
        mem.retain(
            RetainDoc::new("mimir:calendar:default:uid-1")
                .tag("src:calendar")
                .text("Original event"),
        )
        .await
        .unwrap();
        let tool = MemoryRememberTool::new(mem.clone());
        for protected in ["mimir:calendar:default:uid-1", "mimir:feedback:approval-1"] {
            let err = tool
                .call(json!({"content": "Overwrite", "document_id": protected}))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{err}");
            assert!(err.to_string().contains("managed by Mimir"), "{err}");
        }
        assert_eq!(
            mem.document("mimir:calendar:default:uid-1").unwrap().1,
            vec!["Original event"],
            "protected document must be unchanged"
        );
        // An explicit harness document id still works.
        tool.call(json!({"content": "New fact", "document_id": "mimir:harness:fact-1"}))
            .await
            .unwrap();
        assert!(mem.document("mimir:harness:fact-1").is_some());
    }

    #[tokio::test]
    async fn forget_tool_deletes_documents_but_refuses_feedback() {
        let mem = Arc::new(FakeMemory::new());
        mem.retain(RetainDoc::new("mimir:test:1").text("a fact"))
            .await
            .unwrap();
        let tool = MemoryForgetTool::new(mem.clone());
        let out = tool
            .call(json!({"document_id": "mimir:test:1"}))
            .await
            .unwrap();
        assert!(out.contains("Forgot document mimir:test:1"));
        assert_eq!(mem.document_count(), 0);

        let refused = tool
            .call(json!({"document_id": "mimir:feedback:approval-1"}))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("refusing"), "{refused}");
    }

    #[test]
    fn registry_subset_skips_unknown_names() {
        let mem = Arc::new(FakeMemory::new());
        let registry = default_registry(mem);
        let subset = registry.subset(&["memory_recall".into(), "not_a_tool".into()]);
        assert_eq!(subset.names(), vec!["memory_recall".to_string()]);
        assert!(subset.specs().iter().any(|s| s.name == "memory_recall"));
    }

    #[test]
    fn encode_path_segment_escapes_spaces() {
        assert_eq!(encode_path_segment("New York"), "New%20York");
        assert_eq!(encode_path_segment("Auckland-Airport"), "Auckland-Airport");
    }
}
