//! OpenAI-compatible chat-completions client.
//!
//! Only what Mimir needs: a non-streaming `chat` call with optional function
//! tools, mapping to and from Mimir-owned [`Message`] / [`ToolCall`] types so
//! the wire format stays in this module.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::config::LlmConfig;

/// Errors returned by the LLM client.
#[derive(Debug, Error)]
pub enum LlmError {
    /// Missing or invalid configuration.
    #[error("LLM configuration error: {0}")]
    Config(String),
    /// Transport failure or timeout.
    #[error("LLM request failed: {0}")]
    Http(String),
    /// The provider answered with an error status.
    #[error("LLM provider returned HTTP {status}: {body}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Truncated response body.
        body: String,
    },
    /// The provider answered with something unexpected.
    #[error("LLM provider returned an unexpected response: {0}")]
    Protocol(String),
}

/// Who authored a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// System prompt.
    System,
    /// User turn.
    User,
    /// Assistant turn.
    Assistant,
    /// Tool result.
    Tool,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// A tool call requested by the assistant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-supplied call id (echoed on the tool result message).
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments string (may be empty).
    pub arguments: String,
}

/// A chat message in Mimir's own shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Author role.
    pub role: Role,
    /// Text content (empty for pure tool-call assistant turns).
    pub content: String,
    /// Tool calls issued by the assistant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// The tool call this message answers (tool results only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    /// A system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// An assistant message carrying tool calls.
    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
        }
    }

    /// A tool result message.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// A tool schema advertised to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// One-line description of what the tool does.
    pub description: String,
    /// JSON Schema for the tool's arguments.
    pub parameters: Value,
}

/// The assistant's reply to a chat call.
#[derive(Debug, Clone, PartialEq)]
pub struct AssistantReply {
    /// Text content (empty when the model only issued tool calls).
    pub content: String,
    /// Requested tool calls (empty when the model answered directly).
    pub tool_calls: Vec<ToolCall>,
}

/// An OpenAI-compatible chat client.
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
}

impl std::fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmClient")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    "<empty>"
                } else {
                    "***"
                },
            )
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .finish()
    }
}

impl LlmClient {
    /// Build a client from configuration.
    pub fn new(config: &LlmConfig) -> Result<Self, LlmError> {
        if config.base_url.trim().is_empty() {
            return Err(LlmError::Config("llm base_url is empty".into()));
        }
        if config.model.trim().is_empty() {
            return Err(LlmError::Config("llm model is empty".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .build()
            .map_err(|e| LlmError::Config(format!("HTTP client build failed: {e}")))?;
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
        })
    }

    /// The configured model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Send one chat completion request, with optional tools.
    pub async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<AssistantReply, LlmError> {
        let wire_messages: Vec<Value> = messages.iter().map(serialize_message).collect();
        let mut body = serde_json::Map::new();
        body.insert("model".into(), json!(self.model));
        body.insert("messages".into(), json!(wire_messages));
        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), json!(wire_tools));
        }
        if let Some(max_tokens) = self.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(temperature) = self.temperature {
            body.insert("temperature".into(), json!(temperature));
        }

        let url = format!("{}/chat/completions", self.base_url);
        let mut request = self.http.post(&url).json(&Value::Object(body));
        if !self.api_key.trim().is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let resp = request
            .send()
            .await
            .map_err(|e| LlmError::Http(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| LlmError::Http(format!("reading response body failed: {e}")))?;
        if !status.is_success() {
            return Err(LlmError::Api {
                status: status.as_u16(),
                body: truncate(&text, 400),
            });
        }
        parse_response(&text)
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn serialize_message(message: &Message) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("role".into(), json!(message.role.as_str()));
    obj.insert("content".into(), json!(message.content));
    match message.role {
        Role::Assistant if !message.tool_calls.is_empty() => {
            let calls: Vec<Value> = message
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": { "name": call.name, "arguments": call.arguments }
                    })
                })
                .collect();
            obj.insert("tool_calls".into(), json!(calls));
        }
        Role::Tool => {
            obj.insert(
                "tool_call_id".into(),
                json!(message.tool_call_id.clone().unwrap_or_default()),
            );
        }
        _ => {}
    }
    Value::Object(obj)
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    message: Option<ResponseMessage>,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ResponseToolCall>>,
}

#[derive(Debug, Deserialize)]
struct ResponseToolCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: ResponseFunction,
}

#[derive(Debug, Default, Deserialize)]
struct ResponseFunction {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

fn parse_response(body: &str) -> Result<AssistantReply, LlmError> {
    let parsed: ChatCompletionResponse = serde_json::from_str(body)
        .map_err(|e| LlmError::Protocol(format!("invalid chat completion JSON: {e}")))?;
    let message = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message)
        .ok_or_else(|| LlmError::Protocol("response contained no choices".into()))?;
    let content = message.content.unwrap_or_default();
    let tool_calls = message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .map(|call| ToolCall {
            id: call.id,
            name: call.function.name,
            arguments: call.function.arguments,
        })
        .collect();
    Ok(AssistantReply {
        content,
        tool_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client_for(server: &MockServer) -> LlmClient {
        LlmClient::new(&LlmConfig {
            base_url: server.uri(),
            api_key: "test-key".into(),
            model: "test-model".into(),
            max_tokens: Some(256),
            temperature: None,
            timeout_secs: 10,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn direct_answer_is_returned() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "test-model",
                "messages": [
                    {"role": "system", "content": "You are Mimir."},
                    {"role": "user", "content": "Hello"}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "Hi there." } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server);
        let reply = client
            .chat(
                &[Message::system("You are Mimir."), Message::user("Hello")],
                &[],
            )
            .await
            .unwrap();
        assert_eq!(reply.content, "Hi there.");
        assert!(reply.tool_calls.is_empty());
    }

    #[tokio::test]
    async fn tool_calls_are_parsed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({
                "tools": [{ "type": "function", "function": { "name": "memory_recall" } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": { "name": "memory_recall", "arguments": "{\"query\":\"travel\"}" }
                    }]
                }}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server);
        let tools = vec![ToolSpec {
            name: "memory_recall".into(),
            description: "Recall".into(),
            parameters: json!({"type": "object"}),
        }];
        let reply = client
            .chat(&[Message::user("What do I know?")], &tools)
            .await
            .unwrap();
        assert!(reply.content.is_empty());
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call-1");
        assert_eq!(reply.tool_calls[0].name, "memory_recall");
        assert_eq!(reply.tool_calls[0].arguments, "{\"query\":\"travel\"}");
    }

    #[tokio::test]
    async fn tool_result_message_serialises_with_tool_call_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({
                "messages": [
                    {"role": "assistant", "tool_calls": [{"id": "call-1", "type": "function", "function": {"name": "t"}}]},
                    {"role": "tool", "tool_call_id": "call-1", "content": "result"}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "done" } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server);
        let messages = vec![
            Message::assistant_tool_calls(
                "",
                vec![ToolCall {
                    id: "call-1".into(),
                    name: "t".into(),
                    arguments: "{}".into(),
                }],
            ),
            Message::tool("call-1", "result"),
        ];
        let reply = client.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content, "done");
    }

    #[tokio::test]
    async fn api_error_status_is_surfaced() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .mount(&server)
            .await;
        let client = client_for(&server);
        let err = client.chat(&[Message::user("hi")], &[]).await.unwrap_err();
        match err {
            LlmError::Api { status, body } => {
                assert_eq!(status, 429);
                assert!(body.contains("rate limited"));
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malformed_response_is_a_protocol_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"choices\":[]}"))
            .mount(&server)
            .await;
        let client = client_for(&server);
        let err = client.chat(&[Message::user("hi")], &[]).await.unwrap_err();
        assert!(matches!(err, LlmError::Protocol(_)));
    }

    #[test]
    fn new_rejects_empty_model() {
        let cfg = LlmConfig {
            model: " ".into(),
            ..LlmConfig::default()
        };
        assert!(matches!(LlmClient::new(&cfg), Err(LlmError::Config(_))));
    }
}
