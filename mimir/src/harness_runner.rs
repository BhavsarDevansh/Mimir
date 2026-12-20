//! Bridges the agency layer's [`AgentRunner`] boundary to the bounded
//! harness in `mimir-core`.

use std::sync::Arc;

use async_trait::async_trait;
use mimir_agency::{AgencyError, AgentRunOutput, AgentRunRequest, AgentRunner, Ledger};
use mimir_core::config::Config;
use mimir_core::harness::{
    DEFAULT_SYSTEM_PROMPT, Harness, HarnessConfig, HarnessEvent, HarnessRequest, default_tool_names,
};
use mimir_core::llm::LlmClient;
use mimir_core::tools::ToolRegistry;
use mimir_core::tools::builtins::default_registry;
use mimir_memory::Memory;

use crate::tools::{
    CalendarSearchTool, CreateReminderTool, EmailSearchTool, ProposeForgetTool,
    TOOL_CALENDAR_SEARCH, TOOL_CREATE_REMINDER, TOOL_EMAIL_SEARCH,
};

/// Runs bounded agent harnesses for daemon-triggered rules.
pub struct HarnessRunner {
    llm: Arc<LlmClient>,
    tools: Arc<ToolRegistry>,
    config: HarnessConfig,
    email_search_enabled: bool,
}

impl HarnessRunner {
    /// Build the runner from daemon config, the memory backend, and the
    /// operational ledger (for the typed `calendar_search` tool).
    pub fn from_config(
        config: &Config,
        memory: Arc<dyn Memory>,
        ledger: Ledger,
    ) -> Result<Self, AgencyError> {
        let llm = LlmClient::new(&config.llm)
            .map_err(|e| AgencyError::Agent(format!("LLM client init failed: {e}")))?;
        let mut tools = default_registry(memory);
        tools.register(Arc::new(CalendarSearchTool::new(ledger.clone())));
        tools.register(Arc::new(CreateReminderTool::new(ledger.clone())));
        tools.register(Arc::new(ProposeForgetTool::new(ledger)));
        let mail_root = config.email.resolved_mail_root();
        let email_search_enabled = mail_root.is_some();
        tools.register(Arc::new(EmailSearchTool::new(mail_root)));
        let harness_config = HarnessConfig {
            max_rounds: config.agent.max_rounds,
            max_seconds: config.agent.max_seconds,
            max_calls_per_tool: config.agent.max_calls_per_tool,
            system_prompt: config
                .agent
                .system_prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
        };
        Ok(Self {
            llm: Arc::new(llm),
            tools: Arc::new(tools),
            config: harness_config,
            email_search_enabled,
        })
    }
}

#[async_trait]
impl AgentRunner for HarnessRunner {
    async fn run(&self, request: AgentRunRequest) -> Result<AgentRunOutput, AgencyError> {
        let tool_names = if request.tools.is_empty() {
            let mut names = default_tool_names();
            names.push(TOOL_CALENDAR_SEARCH.to_string());
            names.push(TOOL_CREATE_REMINDER.to_string());
            if self.email_search_enabled {
                names.push(TOOL_EMAIL_SEARCH.to_string());
            }
            names
        } else {
            request.tools.clone()
        };
        let subset = self.tools.subset(&tool_names);
        let tool_count = subset.len();
        if tool_count == 0 {
            return Err(AgencyError::Agent(format!(
                "rule `{}` allows no registered tools (allowed: {})",
                request.rule_name,
                tool_names.join(", ")
            )));
        }

        let mut context: Vec<String> = Vec::new();
        if let Some(model) = &request.mental_model {
            if let Some(content) = model.content.as_deref() {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    context.push(format!(
                        "User preference profile ({}): {}",
                        model.name, trimmed
                    ));
                }
            }
        }
        for evidence in &request.evidence {
            let kind = evidence.fact_type.as_deref().unwrap_or("memory");
            context.push(format!("[{kind}] {}", evidence.text));
        }
        for block in &request.context {
            context.push(format!("[context:{}] {}", block.source, block.text));
        }

        let harness = Harness::new(
            Arc::clone(&self.llm),
            Arc::new(subset),
            HarnessConfig {
                max_rounds: request.max_turns.unwrap_or(self.config.max_rounds).max(1),
                max_seconds: request
                    .max_seconds
                    .unwrap_or(self.config.max_seconds)
                    .max(1),
                system_prompt: self.config.system_prompt.clone(),
                ..self.config.clone()
            },
        );
        let harness = harness.with_observer(Arc::new(|event: HarnessEvent| match event {
            HarnessEvent::ToolStarted {
                round,
                name,
                arguments,
            } => {
                let preview: String = arguments.chars().take(120).collect();
                tracing::info!(round, tool = %name, args = %preview, "agent tool started");
            }
            HarnessEvent::ToolFinished {
                round,
                name,
                duration_ms,
                is_error,
                ..
            } => {
                tracing::info!(round, tool = %name, duration_ms, is_error, "agent tool finished");
            }
        }));
        let outcome = harness
            .run(HarnessRequest {
                task: request.goal,
                context,
            })
            .await
            .map_err(|e| AgencyError::Agent(e.to_string()))?;
        Ok(AgentRunOutput {
            text: outcome.text,
            tool_calls: outcome.tool_invocations.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_agency::{ContextBlock, EventUpcoming, Trigger, TriggerKind, TriggerPayload};
    use mimir_core::config::Config;
    use mimir_memory::{FakeMemory, RetainDoc};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn harness_passes_context_packs_and_registers_calendar_search() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "ok" }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = Config::default();
        config.llm.base_url = server.uri();
        config.llm.api_key = "test-key".into();
        let memory: Arc<dyn Memory> = Arc::new(FakeMemory::new());
        memory
            .retain(RetainDoc::new("mimir:test:1").text("prefers aisle seats"))
            .await
            .unwrap();
        let ledger = Ledger::open_in_memory().await.unwrap();
        let runner = HarnessRunner::from_config(&config, memory, ledger).unwrap();

        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let trigger = Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:test",
            now,
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: now,
                ends_at: None,
                location: None,
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: None,
            }),
        );
        let output = runner
            .run(AgentRunRequest {
                rule_name: "flight.prep".into(),
                goal: "Write a brief.".into(),
                trigger,
                evidence: vec![],
                mental_model: None,
                context: vec![ContextBlock {
                    source: "calendar_window".into(),
                    text: "Calendar from ...: Dentist at 09:30".into(),
                }],
                tools: vec![],
                max_turns: Some(1),
                max_seconds: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(output.text, "ok");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(
            body.contains("[context:calendar_window]"),
            "context pack missing from request: {body}"
        );
        assert!(
            body.contains("Dentist at 09:30"),
            "context text missing from request: {body}"
        );
        assert!(
            body.contains("\"calendar_search\""),
            "calendar_search tool missing from request: {body}"
        );
        assert!(
            body.contains("\"create_reminder\""),
            "create_reminder tool missing from request: {body}"
        );
        assert!(
            body.contains("\"memory_forget\""),
            "memory_forget tool missing from request: {body}"
        );
    }
}
