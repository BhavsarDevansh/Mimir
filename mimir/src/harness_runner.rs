//! Bridges the agency layer's [`AgentRunner`] boundary to the bounded
//! harness in `mimir-core`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mimir_agency::{
    AgencyError, AgentRunOutput, AgentRunRequest, AgentRunner, DeliverAction, Ledger,
};
use mimir_core::config::Config;
use mimir_core::harness::{
    DEFAULT_SYSTEM_PROMPT, Harness, HarnessConfig, HarnessEvent, HarnessRequest, default_tool_names,
};
use mimir_core::llm::LlmClient;
use mimir_core::tools::ToolRegistry;
use mimir_core::tools::builtins::default_registry;
use mimir_memory::Memory;

use crate::calendar_write::CalendarWriter;
use crate::tools::{
    CalendarSearchTool, CreateCalendarEventTool, CreateReminderTool, EmailSearchTool,
    ProposeForgetTool, ProposedCreateCalendarEventTool, ProposedCreateReminderTool,
    TOOL_CALENDAR_SEARCH, TOOL_CREATE_CALENDAR_EVENT, TOOL_CREATE_REMINDER, TOOL_EMAIL_SEARCH,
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
        let mut tools = default_registry(Arc::clone(&memory));
        // Re-register maps with the configured endpoints (defaults otherwise).
        if let Ok(maps) = mimir_core::maps::MapsLookupTool::from_config(&config.maps) {
            tools.register(Arc::new(maps));
        }
        tools.register(Arc::new(CalendarSearchTool::new(ledger.clone())));
        tools.register(Arc::new(CreateReminderTool::new(ledger.clone())));
        let writer = Arc::new(CalendarWriter::new(
            Arc::new(config.clone()),
            ledger.clone(),
            memory,
        ));
        tools.register(Arc::new(CreateCalendarEventTool::new(writer)));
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
            names.push(TOOL_CREATE_CALENDAR_EVENT.to_string());
            if self.email_search_enabled {
                names.push(TOOL_EMAIL_SEARCH.to_string());
            }
            names
        } else {
            request.tools.clone()
        };
        let mut subset = self.tools.subset(&tool_names);
        let tool_count = subset.len();
        if tool_count == 0 {
            return Err(AgencyError::Agent(format!(
                "rule `{}` allows no registered tools (allowed: {})",
                request.rule_name,
                tool_names.join(", ")
            )));
        }
        // Inside a rule run, reminder and calendar-event creation are typed
        // proposals: the engine routes them through the rule's policy instead
        // of applying them directly.
        let proposals: Arc<Mutex<Vec<DeliverAction>>> = Arc::new(Mutex::new(Vec::new()));
        if subset.get(TOOL_CREATE_REMINDER).is_some() {
            subset.register(Arc::new(ProposedCreateReminderTool::new(
                Arc::clone(&proposals),
                request.rule_name.clone(),
            )));
        }
        if subset.get(TOOL_CREATE_CALENDAR_EVENT).is_some() {
            subset.register(Arc::new(ProposedCreateCalendarEventTool::new(
                Arc::clone(&proposals),
                request.rule_name.clone(),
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
        let proposals = proposals.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(AgentRunOutput {
            text: outcome.text,
            tool_calls: outcome.tool_invocations.len(),
            proposals,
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

    #[tokio::test]
    async fn rule_runs_turn_create_reminder_calls_into_proposals() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_mock = calls.clone();
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "create_reminder",
                                        "arguments": "{\"title\":\"Check visa\",\"in\":\"3d\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "I proposed a reminder." }
                        }]
                    }))
                }
            })
            .mount(&server)
            .await;

        let mut config = Config::default();
        config.llm.base_url = server.uri();
        config.llm.api_key = "test-key".into();
        let memory: Arc<dyn Memory> = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let runner = HarnessRunner::from_config(&config, memory, ledger.clone()).unwrap();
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
                goal: "Set a reminder if needed.".into(),
                trigger,
                evidence: vec![],
                mental_model: None,
                context: vec![],
                tools: vec!["create_reminder".into()],
                max_turns: Some(2),
                max_seconds: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(output.text, "I proposed a reminder.");
        assert_eq!(output.proposals.len(), 1);
        match &output.proposals[0] {
            DeliverAction::CreateReminder { title, source, .. } => {
                assert_eq!(title, "Check visa");
                assert_eq!(source, "rule:flight.prep");
            }
            other => panic!("expected create_reminder proposal, got {other:?}"),
        }
        assert!(
            ledger.reminders(false, 10).await.unwrap().is_empty(),
            "a rule-run proposal must not create the reminder before policy"
        );
    }

    #[tokio::test]
    async fn rule_runs_turn_create_calendar_event_calls_into_proposals() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/default/banks/devansh/memories"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true, "bank_id": "devansh", "items_count": 1,
                "async": true, "operation_id": "op-retain"
            })))
            .mount(&server)
            .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_mock = calls.clone();
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "create_calendar_event",
                                        "arguments": "{\"title\":\"Flat viewing\",\"starts_at\":\"2026-12-22T17:00:00Z\",\"duration\":\"30m\",\"location\":\"Lavender Hill, Clapham\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "I proposed a calendar event." }
                        }]
                    }))
                }
            })
            .mount(&server)
            .await;

        let mut config = Config::default();
        config.llm.base_url = server.uri();
        config.llm.api_key = "test-key".into();
        let memory: Arc<dyn Memory> = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let runner = HarnessRunner::from_config(&config, memory, ledger.clone()).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let trigger = Trigger::new(
            TriggerKind::Connector,
            "email.received:email:test",
            now,
            vec![],
            TriggerPayload::EmailReceived(mimir_agency::EmailReceived {
                email_id: "email:test:1".into(),
                account: "gmail".into(),
                folder: "Inbox".into(),
                subject: "Viewing confirmation".into(),
                from_email: "agent@example.com".into(),
                from_name: Some("Agent".into()),
                received_at: now,
                snippet: "See you at 5pm".into(),
            }),
        );
        let output = runner
            .run(AgentRunRequest {
                rule_name: "email.tickets".into(),
                goal: "Add confirmed appointments to the calendar.".into(),
                trigger,
                evidence: vec![],
                mental_model: None,
                context: vec![],
                tools: vec!["create_calendar_event".into()],
                max_turns: Some(2),
                max_seconds: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(output.text, "I proposed a calendar event.");
        assert_eq!(output.proposals.len(), 1);
        match &output.proposals[0] {
            DeliverAction::CalendarEvent {
                title,
                location,
                starts_at,
                ends_at,
                ..
            } => {
                assert_eq!(title, "Flat viewing");
                assert_eq!(location.as_deref(), Some("Lavender Hill, Clapham"));
                assert_eq!(starts_at.to_rfc3339(), "2026-12-22T17:00:00+00:00");
                assert_eq!(ends_at.to_rfc3339(), "2026-12-22T17:30:00+00:00");
            }
            other => panic!("expected calendar_event proposal, got {other:?}"),
        }
        assert!(
            ledger.events().await.unwrap().is_empty(),
            "a rule-run proposal must not create the event before policy"
        );
    }

    #[tokio::test]
    async fn maps_tool_uses_the_configured_endpoints_inside_the_harness() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "lat": "51.4662098",
                "lon": "-0.1520452",
                "display_name": "Lavender Hill, Clapham Junction, London"
            }])))
            .expect(1)
            .mount(&server)
            .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_mock = calls.clone();
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "maps_lookup",
                                        "arguments": "{\"place\":\"Lavender Hill, Clapham\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "It is in Clapham Junction." }
                        }]
                    }))
                }
            })
            .mount(&server)
            .await;

        let mut config = Config::default();
        config.llm.base_url = server.uri();
        config.llm.api_key = "test-key".into();
        config.maps.geocode_url = server.uri();
        let memory: Arc<dyn Memory> = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let runner = HarnessRunner::from_config(&config, memory, ledger).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let trigger = Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:calendar:mimir:mimir-abc",
            now,
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:mimir:mimir-abc".into(),
                title: "Flat viewing".into(),
                starts_at: now,
                ends_at: None,
                location: Some("Lavender Hill, Clapham".into()),
                event_kind: "appointment".into(),
                attendees: vec![],
                document_id: None,
            }),
        );
        let output = runner
            .run(AgentRunRequest {
                rule_name: "test".into(),
                goal: "Where is the viewing?".into(),
                trigger,
                evidence: vec![],
                mental_model: None,
                context: vec![],
                tools: vec![],
                max_turns: Some(3),
                max_seconds: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(output.text, "It is in Clapham Junction.");
        // The second LLM request carried the geocoder's answer back to the model.
        let requests = server.received_requests().await.unwrap();
        let chat_bodies: Vec<String> = requests
            .iter()
            .filter(|request| request.url.path() == "/chat/completions")
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect();
        assert_eq!(chat_bodies.len(), 2, "{chat_bodies:?}");
        assert!(
            chat_bodies[1].contains("51.4662") && chat_bodies[1].contains("Lavender Hill"),
            "tool result missing from the second request: {}",
            chat_bodies[1]
        );
    }
}
