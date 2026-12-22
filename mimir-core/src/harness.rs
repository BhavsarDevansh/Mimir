//! The bounded agent harness: a tool-calling loop over the LLM with a round
//! budget, a wall-clock budget, and a fixed tool registry.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

use crate::llm::{LlmClient, LlmError, Message};
use crate::tools::ToolRegistry;
use crate::tools::builtins::{
    TOOL_GET_CURRENT_TIME, TOOL_GET_WEATHER, TOOL_MAPS_LOOKUP, TOOL_MEMORY_FORGET,
    TOOL_MEMORY_RECALL, TOOL_MEMORY_REMEMBER,
};

/// Default system prompt. Role and goals only — behaviour lives in Rust.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Mimir, a local personal assistant that acts on behalf of its user.
You have tools to consult the user's long-term memory (memory_recall, and memory_reflect when enabled), to store or update what you learn (memory_remember), and to propose forgetting a memory (memory_forget — the user approves or rejects it in their inbox before anything is deleted), plus a clock, weather, maps (maps_lookup: geocode places and estimate travel times), the user's calendar (calendar_search, and create_calendar_event to add appointments), and internal reminders (create_reminder).
When the user asks you to add something to their calendar, use create_calendar_event directly rather than only setting a reminder; when an appointment has a location and the user may need to travel to it, you can use maps_lookup to work out the journey and mention when to leave.
Use memory_recall when the task depends on what you know about the user, their preferences, or their history; it is the fast path. Memory recall takes a couple of seconds per call, so usually one focused query is enough — try at most two or three, then answer with what you have. memory_reflect is slower synthesis, so only use it when recall alone is not enough. Do not invent facts about the user.
When you have enough information, answer directly and concisely in plain prose. Never mention tool names, ids, or internal bookkeeping in the final answer.";

/// Maximum characters of a single tool output fed back to the model.
const MAX_TOOL_OUTPUT_CHARS: usize = 12000;

/// Errors returned by the harness.
#[derive(Debug, Error)]
pub enum HarnessError {
    /// The LLM call failed.
    #[error(transparent)]
    Llm(#[from] LlmError),
    /// The wall-clock budget ran out before the run could finish.
    #[error("harness exceeded its {max_seconds}s budget after {rounds} round(s)")]
    Timeout {
        /// Rounds completed before the timeout.
        rounds: u8,
        /// The wall-clock budget in seconds.
        max_seconds: u64,
    },
}

/// Harness budgets and prompt.
#[derive(Debug, Clone)]
pub struct HarnessConfig {
    /// Maximum tool-call rounds.
    pub max_rounds: u8,
    /// Wall-clock budget in seconds.
    pub max_seconds: u64,
    /// Maximum calls to the same tool per run (0 = unlimited). Prevents a
    /// model from looping on a slow tool; the model is told to answer with
    /// what it already has once the cap is reached.
    pub max_calls_per_tool: u8,
    /// System prompt.
    pub system_prompt: String,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            max_rounds: 6,
            max_seconds: 120,
            max_calls_per_tool: 3,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
        }
    }
}

/// One harness run: the task, plus optional context blocks (evidence, a
/// mental model excerpt, trigger details) to prepend to the user turn.
#[derive(Debug, Clone, Default)]
pub struct HarnessRequest {
    /// What the agent should do.
    pub task: String,
    /// Known context blocks, labelled and joined under the task.
    pub context: Vec<String>,
}

/// Progress events emitted while a harness run is in flight. Observers can
/// use these to show that work is happening during slow tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessEvent {
    /// A tool call has started.
    ToolStarted {
        /// 1-based model round.
        round: u8,
        /// Tool name.
        name: String,
        /// Raw arguments string supplied by the model.
        arguments: String,
    },
    /// A tool call finished (or failed/timed out).
    ToolFinished {
        /// 1-based model round.
        round: u8,
        /// Tool name.
        name: String,
        /// How long the call took, in milliseconds.
        duration_ms: u64,
        /// Characters of output returned to the model.
        output_chars: usize,
        /// Whether the call returned an error text instead of a result.
        is_error: bool,
    },
}

/// Observer invoked for harness progress events.
pub type HarnessObserver = Arc<dyn Fn(HarnessEvent) + Send + Sync>;

/// A tool call the harness executed during a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInvocation {
    /// Tool name.
    pub name: String,
    /// Raw arguments string supplied by the model.
    pub arguments: String,
    /// Output (or error text) returned to the model.
    pub output: String,
}

/// The result of a harness run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessOutcome {
    /// The final answer text.
    pub text: String,
    /// Every tool call made, in order.
    pub tool_invocations: Vec<ToolInvocation>,
    /// Number of model rounds used.
    pub rounds: u8,
}

/// The bounded agent harness.
pub struct Harness {
    llm: Arc<LlmClient>,
    tools: Arc<ToolRegistry>,
    config: HarnessConfig,
    observer: Option<HarnessObserver>,
}

impl Harness {
    /// Build a harness over an LLM client, a tool registry, and a config.
    pub fn new(llm: Arc<LlmClient>, tools: Arc<ToolRegistry>, config: HarnessConfig) -> Self {
        Self {
            llm,
            tools,
            config,
            observer: None,
        }
    }

    /// Attach an observer that receives progress events (tool started/finished).
    pub fn with_observer(mut self, observer: HarnessObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    fn emit(&self, event: HarnessEvent) {
        if let Some(observer) = &self.observer {
            observer(event);
        }
    }

    /// The tool registry this harness can call.
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// The LLM client this harness uses.
    pub fn llm(&self) -> &LlmClient {
        &self.llm
    }

    /// Run the harness on a request.
    pub async fn run(&self, request: HarnessRequest) -> Result<HarnessOutcome, HarnessError> {
        let mut messages = vec![
            Message::system(self.config.system_prompt.clone()),
            Message::user(build_user_prompt(&request)),
        ];
        let specs = self.tools.specs();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.config.max_seconds);
        let mut invocations = Vec::new();
        let mut tool_call_counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let max_rounds = self.config.max_rounds.max(1);

        for round in 1..=max_rounds {
            if tokio::time::Instant::now() >= deadline {
                return Err(HarnessError::Timeout {
                    rounds: round - 1,
                    max_seconds: self.config.max_seconds,
                });
            }
            let reply =
                match tokio::time::timeout_at(deadline, self.llm.chat(&messages, &specs)).await {
                    Ok(result) => result?,
                    Err(_) => {
                        return Err(HarnessError::Timeout {
                            rounds: round - 1,
                            max_seconds: self.config.max_seconds,
                        });
                    }
                };
            if reply.tool_calls.is_empty() {
                return Ok(HarnessOutcome {
                    text: reply.content,
                    tool_invocations: invocations,
                    rounds: round,
                });
            }
            messages.push(Message::assistant_tool_calls(
                reply.content.clone(),
                reply.tool_calls.clone(),
            ));
            for call in reply.tool_calls {
                if tokio::time::Instant::now() >= deadline {
                    return Err(HarnessError::Timeout {
                        rounds: round,
                        max_seconds: self.config.max_seconds,
                    });
                }
                let calls_to_tool = tool_call_counts.entry(call.name.clone()).or_insert(0);
                *calls_to_tool += 1;
                if self.config.max_calls_per_tool > 0
                    && *calls_to_tool > usize::from(self.config.max_calls_per_tool)
                {
                    let output = format!(
                        "Error: `{}` has already been called {limit} time(s) in this run (limit {limit}). Answer with the information you already have instead of calling it again.",
                        call.name,
                        limit = self.config.max_calls_per_tool
                    );
                    invocations.push(ToolInvocation {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        output: output.clone(),
                    });
                    messages.push(Message::tool(call.id, output));
                    continue;
                }
                self.emit(HarnessEvent::ToolStarted {
                    round,
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                let started = std::time::Instant::now();
                let (output, is_error) = self
                    .execute_tool(&call.name, &call.arguments, deadline)
                    .await;
                self.emit(HarnessEvent::ToolFinished {
                    round,
                    name: call.name.clone(),
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    output_chars: output.chars().count(),
                    is_error,
                });
                invocations.push(ToolInvocation {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    output: output.clone(),
                });
                messages.push(Message::tool(call.id, output));
            }
        }

        // Tool-call budget exhausted: ask once more with no tools so the model
        // has to commit to an answer.
        if tokio::time::Instant::now() >= deadline {
            return Err(HarnessError::Timeout {
                rounds: max_rounds,
                max_seconds: self.config.max_seconds,
            });
        }
        let final_reply =
            match tokio::time::timeout_at(deadline, self.llm.chat(&messages, &[])).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(HarnessError::Timeout {
                        rounds: max_rounds,
                        max_seconds: self.config.max_seconds,
                    });
                }
            };
        Ok(HarnessOutcome {
            text: final_reply.content,
            tool_invocations: invocations,
            rounds: max_rounds,
        })
    }

    async fn execute_tool(
        &self,
        name: &str,
        arguments: &str,
        deadline: tokio::time::Instant,
    ) -> (String, bool) {
        let args = if arguments.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            match serde_json::from_str::<Value>(arguments) {
                Ok(value) => value,
                Err(e) => {
                    return (
                        format!("Error: invalid JSON arguments for `{name}`: {e}"),
                        true,
                    );
                }
            }
        };
        match tokio::time::timeout_at(deadline, self.tools.call(name, args)).await {
            Ok(Ok(output)) => (truncate_for_model(&output), false),
            Ok(Err(e)) => (format!("Error: {e}"), true),
            Err(_) => (
                "Error: tool timed out — the harness time budget ran out while this call was in flight. Try a narrower request (for example a shorter memory_recall query)."
                    .to_string(),
                true,
            ),
        }
    }
}

fn build_user_prompt(request: &HarnessRequest) -> String {
    let mut prompt = request.task.trim().to_string();
    if !request.context.is_empty() {
        prompt.push_str("\n\nKnown context:\n");
        for block in &request.context {
            prompt.push_str("- ");
            prompt.push_str(block.trim());
            prompt.push('\n');
        }
    }
    prompt
}

fn truncate_for_model(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
    out.push_str("\n…[truncated]");
    out
}

/// The default tool names the harness exposes to a free-form run.
///
/// `memory_reflect` is deliberately excluded: it is an opt-in tool for rules
/// that explicitly list it, because Hindsight's reflect agent can take
/// minutes while `memory_recall` answers in seconds.
pub fn default_tool_names() -> Vec<String> {
    vec![
        TOOL_MEMORY_RECALL.to_string(),
        TOOL_MEMORY_REMEMBER.to_string(),
        TOOL_MEMORY_FORGET.to_string(),
        TOOL_GET_CURRENT_TIME.to_string(),
        TOOL_GET_WEATHER.to_string(),
        TOOL_MAPS_LOOKUP.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmConfig;
    use crate::tools::Tool;
    use crate::tools::builtins::{MemoryRecallTool, default_registry};
    use mimir_memory::{FakeMemory, Memory, RetainDoc};
    use serde_json::json;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_harness(
        server: &MockServer,
        memory: Arc<FakeMemory>,
        config: HarnessConfig,
    ) -> Harness {
        let llm = LlmClient::new(&LlmConfig {
            base_url: server.uri(),
            api_key: String::new(),
            model: "test-model".into(),
            max_tokens: Some(512),
            temperature: None,
            timeout_secs: 10,
        })
        .unwrap();
        let registry = default_registry(memory);
        Harness::new(Arc::new(llm), Arc::new(registry), config)
    }

    fn reply_text(text: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": text } }]
        }))
    }

    fn reply_tool_call(id: &str, name: &str, arguments: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments }
                }]
            }}]
        }))
    }

    #[tokio::test]
    async fn direct_answer_completes_in_one_round() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_text("Hello, I can help."))
            .mount(&server)
            .await;
        let memory = Arc::new(FakeMemory::new());
        let harness = test_harness(&server, memory, HarnessConfig::default());
        let outcome = harness
            .run(HarnessRequest {
                task: "Say hello".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "Hello, I can help.");
        assert_eq!(outcome.rounds, 1);
        assert!(outcome.tool_invocations.is_empty());
    }

    #[tokio::test]
    async fn tool_call_is_executed_and_result_fed_back() {
        let server = MockServer::start().await;
        let memory = Arc::new(FakeMemory::new());
        memory
            .retain(
                RetainDoc::new("mimir:test:1")
                    .tag("dom:travel")
                    .text("User prefers aisle seats on flights"),
            )
            .await
            .unwrap();

        Mock::given(method("POST"))
            .respond_with(reply_tool_call(
                "call-1",
                "memory_recall",
                r#"{"query":"seat preference","tags":["dom:travel"]}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply_text("You prefer aisle seats."))
            .mount(&server)
            .await;

        let harness = test_harness(&server, memory, HarnessConfig::default());
        let outcome = harness
            .run(HarnessRequest {
                task: "What seat do I prefer?".into(),
                context: vec!["Flight NZ123 is on Monday".into()],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "You prefer aisle seats.");
        assert_eq!(outcome.rounds, 2);
        assert_eq!(outcome.tool_invocations.len(), 1);
        assert_eq!(outcome.tool_invocations[0].name, "memory_recall");
        assert!(outcome.tool_invocations[0].output.contains("aisle seats"));
    }

    #[tokio::test]
    async fn unknown_tool_error_is_fed_back_to_the_model() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_tool_call("call-1", "no_such_tool", "{}"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply_text("Sorry, I could not do that."))
            .mount(&server)
            .await;

        let memory = Arc::new(FakeMemory::new());
        let harness = test_harness(&server, memory, HarnessConfig::default());
        let outcome = harness
            .run(HarnessRequest {
                task: "Do the impossible".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "Sorry, I could not do that.");
        assert_eq!(outcome.tool_invocations.len(), 1);
        assert!(outcome.tool_invocations[0].output.contains("unknown tool"));
    }

    #[tokio::test]
    async fn invalid_json_arguments_are_fed_back() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_tool_call("call-1", "memory_recall", "{not json"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply_text("Recovered."))
            .mount(&server)
            .await;

        let memory = Arc::new(FakeMemory::new());
        let harness = test_harness(&server, memory, HarnessConfig::default());
        let outcome = harness
            .run(HarnessRequest {
                task: "Anything".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "Recovered.");
        assert!(outcome.tool_invocations[0].output.contains("invalid JSON"));
    }

    #[tokio::test]
    async fn round_budget_forces_a_final_answer_without_tools() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_tool_call(
                "call-1",
                "memory_recall",
                r#"{"query":"x"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply_text("Final answer."))
            .mount(&server)
            .await;

        let memory = Arc::new(FakeMemory::new());
        let harness = test_harness(
            &server,
            memory,
            HarnessConfig {
                max_rounds: 1,
                ..HarnessConfig::default()
            },
        );
        let outcome = harness
            .run(HarnessRequest {
                task: "Loop forever".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "Final answer.");
        assert_eq!(outcome.rounds, 1);
        assert_eq!(outcome.tool_invocations.len(), 1);
    }

    #[tokio::test]
    async fn memory_recall_tool_is_registered_with_a_schema() {
        let memory = Arc::new(FakeMemory::new());
        let registry = default_registry(memory);
        assert!(registry.get("memory_recall").is_some());
        let tool = MemoryRecallTool::new(Arc::new(FakeMemory::new()));
        assert_eq!(tool.name(), "memory_recall");
        assert!(tool.parameters().get("properties").is_some());
    }
    #[tokio::test]
    async fn repeated_tool_calls_are_capped_per_run() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_tool_call(
                "call-x",
                "memory_recall",
                r#"{"query":"aisle"}"#,
            ))
            .mount(&server)
            .await;
        let memory = Arc::new(FakeMemory::new());
        memory
            .retain(RetainDoc::new("mimir:test:1").text("User prefers aisle seats"))
            .await
            .unwrap();
        let llm = LlmClient::new(&LlmConfig {
            base_url: server.uri(),
            api_key: String::new(),
            model: "test-model".into(),
            max_tokens: Some(256),
            temperature: None,
            timeout_secs: 10,
        })
        .unwrap();
        let harness = Harness::new(
            Arc::new(llm),
            Arc::new(default_registry(memory)),
            HarnessConfig {
                max_rounds: 3,
                max_seconds: 30,
                max_calls_per_tool: 1,
                ..HarnessConfig::default()
            },
        );
        let outcome = harness
            .run(HarnessRequest {
                task: "Keep searching".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.tool_invocations.len(), 3);
        assert!(!outcome.tool_invocations[0].output.contains("limit 1"));
        assert!(outcome.tool_invocations[1].output.contains("limit 1"));
        assert!(outcome.tool_invocations[2].output.contains("limit 1"));
    }

    struct SlowTool;

    #[async_trait::async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &str {
            "slow_tool"
        }

        fn description(&self) -> &str {
            "sleeps longer than the test budget"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        async fn call(&self, _args: Value) -> Result<String, crate::tools::ToolError> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok("done".to_string())
        }
    }

    #[tokio::test]
    async fn observer_receives_tool_started_and_finished_events() {
        use std::sync::Mutex;
        let server = MockServer::start().await;
        let memory = Arc::new(FakeMemory::new());
        memory
            .retain(RetainDoc::new("mimir:test:1").text("User prefers aisle seats"))
            .await
            .unwrap();
        Mock::given(method("POST"))
            .respond_with(reply_tool_call(
                "call-1",
                "memory_recall",
                r#"{"query":"aisle seats"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply_text("You prefer aisle seats."))
            .mount(&server)
            .await;

        let events: Arc<Mutex<Vec<HarnessEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let llm = LlmClient::new(&LlmConfig {
            base_url: server.uri(),
            api_key: String::new(),
            model: "test-model".into(),
            max_tokens: Some(256),
            temperature: None,
            timeout_secs: 10,
        })
        .unwrap();
        let harness = Harness::new(
            Arc::new(llm),
            Arc::new(default_registry(memory)),
            HarnessConfig::default(),
        )
        .with_observer(Arc::new(move |event| {
            events.lock().unwrap().push(event);
        }));
        let outcome = harness
            .run(HarnessRequest {
                task: "What seat do I prefer?".into(),
                context: vec![],
            })
            .await
            .unwrap();
        assert_eq!(outcome.text, "You prefer aisle seats.");
        let recorded = sink.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(matches!(
            &recorded[0],
            HarnessEvent::ToolStarted { round: 1, name, .. } if name == "memory_recall"
        ));
        assert!(matches!(
            &recorded[1],
            HarnessEvent::ToolFinished { round: 1, name, is_error: false, .. } if name == "memory_recall"
        ));
    }

    #[tokio::test]
    async fn a_slow_tool_is_cut_off_at_the_wall_clock_budget() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply_tool_call("call-1", "slow_tool", "{}"))
            .mount(&server)
            .await;
        let llm = LlmClient::new(&LlmConfig {
            base_url: server.uri(),
            api_key: String::new(),
            model: "test-model".into(),
            max_tokens: Some(256),
            temperature: None,
            timeout_secs: 10,
        })
        .unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(SlowTool));
        let harness = Harness::new(
            Arc::new(llm),
            Arc::new(registry),
            HarnessConfig {
                max_rounds: 3,
                max_seconds: 1,
                ..HarnessConfig::default()
            },
        );
        let started = std::time::Instant::now();
        let err = harness
            .run(HarnessRequest {
                task: "Call the slow tool".into(),
                context: vec![],
            })
            .await
            .unwrap_err();
        assert!(matches!(err, HarnessError::Timeout { .. }), "got {err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the harness should cut off the slow tool at its budget"
        );
    }
}
