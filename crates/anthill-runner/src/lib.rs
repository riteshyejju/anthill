pub mod cli_runner;
pub mod native;
pub mod providers;
pub mod tools;

use anthill_core::Result;
use anthill_sandbox::{Sandbox, SandboxHandle};
use anthill_trail::TrailStore;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use cli_runner::CliRunner;
pub use native::NativeRunner;
pub use providers::{AnthropicProvider, GeminiProvider, OpenAiCompatProvider, build_provider};

/// Conversation role across provider-neutral chat messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// JSON Schema definition for a tool exposed to an LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Tool invocation requested by an assistant turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Result returned to the model after executing a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

/// Provider-neutral chat turn used by [`LlmProvider`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ToolResult>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
        }
    }

    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls,
            tool_result: None,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        let content_str = content.into();
        Self {
            role: Role::Tool,
            content: content_str.clone(),
            tool_calls: Vec::new(),
            tool_result: Some(ToolResult {
                tool_call_id: tool_call_id.into(),
                name: name.into(),
                content: content_str,
                is_error,
            }),
        }
    }
}

/// Request sent to an [`LlmProvider`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub model: String,
    pub system_prompt: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

/// Token consumption reported by a provider turn or aggregated across a task run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }

    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Normalized response from a single [`LlmProvider`] completion turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub stop_reason: Option<String>,
}

/// Provider adapter capable of running chat + tool-calling turns.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse>;
    fn name(&self) -> &'static str;
}

/// Task execution parameters passed to an [`AgentRunner`].
#[derive(Debug, Clone)]
pub struct RunTaskRequest {
    pub actor: String,
    pub task_id: String,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub model: String,
    pub max_turns: usize,
    pub read_only: bool,
}

/// Summary returned when an [`AgentRunner`] completes a task in a chamber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTaskOutcome {
    pub final_response: String,
    pub turns_used: usize,
    pub total_usage: TokenUsage,
    pub handoff_target: Option<String>,
}

/// Uniform interface implemented by both [`NativeRunner`] and [`CliRunner`].
#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn run_task(
        &self,
        req: &RunTaskRequest,
        sandbox: &dyn Sandbox,
        handle: &SandboxHandle,
        trail: &TrailStore,
    ) -> Result<RunTaskOutcome>;
}
