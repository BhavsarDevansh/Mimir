//! Bridges the agency layer's [`AgentRunner`] boundary to the bounded
//! harness in `mimir-core`.

use std::sync::Arc;

use async_trait::async_trait;
use mimir_agency::{AgencyError, AgentRunOutput, AgentRunRequest, AgentRunner};
use mimir_core::config::Config;
use mimir_core::harness::{
    DEFAULT_SYSTEM_PROMPT, Harness, HarnessConfig, HarnessEvent, HarnessRequest, default_tool_names,
};
use mimir_core::llm::LlmClient;
use mimir_core::tools::ToolRegistry;
use mimir_core::tools::builtins::default_registry;
use mimir_memory::Memory;

/// Runs bounded agent harnesses for daemon-triggered rules.
pub struct HarnessRunner {
    llm: Arc<LlmClient>,
    tools: Arc<ToolRegistry>,
    config: HarnessConfig,
}

impl HarnessRunner {
    /// Build the runner from daemon config and the memory backend.
    pub fn from_config(config: &Config, memory: Arc<dyn Memory>) -> Result<Self, AgencyError> {
        let llm = LlmClient::new(&config.llm)
            .map_err(|e| AgencyError::Agent(format!("LLM client init failed: {e}")))?;
        let tools = default_registry(memory);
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
        })
    }
}

#[async_trait]
impl AgentRunner for HarnessRunner {
    async fn run(&self, request: AgentRunRequest) -> Result<AgentRunOutput, AgencyError> {
        let tool_names = if request.tools.is_empty() {
            default_tool_names()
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
