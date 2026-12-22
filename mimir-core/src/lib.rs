//! Mimir core: configuration, the OpenAI-compatible LLM client, the bounded
//! agent harness, and the tools the harness can call.

#![deny(unsafe_code)]

pub mod config;
pub mod harness;
pub mod llm;
pub mod maps;
pub mod tools;

pub use config::Config;
pub use harness::{Harness, HarnessConfig, HarnessError, HarnessOutcome, HarnessRequest};
pub use llm::{AssistantReply, LlmClient, LlmError, Message, Role, ToolCall, ToolSpec};
pub use tools::{Tool, ToolError, ToolRegistry};
