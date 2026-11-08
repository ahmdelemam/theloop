//! Canonical request types (phase-01 plan, agent-loop-spec §2/§12).

use serde::{Deserialize, Serialize};
use the_loop_types::Message;

/// How the model may select tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Named,
}

/// JSON output constraint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum ResponseFormat {
    /// Plain JSON object; the schema (if any) is pasted into the prompt.
    JsonObject,
    /// Strict JSON schema (only when `ModelCaps::json_schema`).
    JsonSchema {
        name: String,
        schema: serde_json::Value,
        strict: bool,
    },
}

/// Reasoning effort hint (forwarded only when the model supports it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

/// A tool as sent over the wire (parameters = JSON Schema).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpecWire {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// One canonical turn request.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRequest {
    /// Resolved provider model id (from alias via the model registry).
    pub model: String,
    /// System prompt, sent separately so the harness can keep it cache-stable.
    pub system: String,
    /// Canonical conversation, provider-neutral.
    pub messages: Vec<Message>,
    /// Tools, already sorted deterministically by the harness (spec §6.1).
    pub tools: Vec<ToolSpecWire>,
    pub tool_choice: ToolChoice,
    /// Only sent if `ModelCaps::supports.parallel_tool_calls`.
    pub parallel_tool_calls: Option<bool>,
    pub max_output_tokens: u32,
    pub response_format: Option<ResponseFormat>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Session id → prompt-cache key where the provider supports it.
    pub cache_key: Option<String>,
}

impl ModelRequest {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: system.into(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: None,
            max_output_tokens: 4096,
            response_format: None,
            reasoning_effort: None,
            cache_key: None,
        }
    }

    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self
    }

    pub fn with_tools(mut self, tools: Vec<ToolSpecWire>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_max_output_tokens(mut self, n: u32) -> Self {
        self.max_output_tokens = n;
        self
    }

    pub fn with_response_format(mut self, fmt: ResponseFormat) -> Self {
        self.response_format = Some(fmt);
        self
    }
}
