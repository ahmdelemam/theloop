//! `Tool` trait + spec types (agent-loop-spec §5.1).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use the_loop_sandbox::{SandboxBackend, SandboxHandle};
use the_loop_types::{ContentBlock, ToolResultPart};

use crate::artifacts::ArtifactStore;
use crate::state::{FileReadLedger, TodosCell};
use crate::tools::skills::SkillsIndex;

/// MCP-2025 tool annotations (spec §5.1) — drives parallelism, approval,
/// replay policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

impl ToolAnnotations {
    pub const fn read_only() -> Self {
        Self {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    pub const fn write() -> Self {
        Self {
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        }
    }

    pub const fn destructive() -> Self {
        Self {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        }
    }
}

/// Where a tool executes (spec §5.1). `Durable` tools (spawn_subagent,
/// request_approval) land in Phase 4 — they must run through the runtime, not
/// inside a journaled closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Local,
    Durable,
}

/// Tool declaration sent to the model and consulted by policies.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    /// `^[a-zA-Z0-9_-]{1,64}$`.
    pub name: String,
    /// Written for the model: when to use, when NOT to use.
    pub description: String,
    /// JSON Schema (draft 2020-12 subset) validated before execution (§5.2).
    pub input_schema: serde_json::Value,
    pub annotations: ToolAnnotations,
    pub kind: ToolKind,
    /// Per-call timeout (default 120s; shell configurable).
    pub timeout: Duration,
    /// Output cap in tokens; larger results spill (spec §5.4).
    pub max_output_tokens: usize,
}

/// One tool call from the model (view over `ContentBlock::ToolUse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
}

impl ToolUse {
    pub fn to_block(&self) -> ContentBlock {
        ContentBlock::ToolUse {
            id: self.id.clone(),
            name: self.name.clone(),
            input: self.input.clone(),
        }
    }
}

impl From<&ContentBlock> for ToolUse {
    fn from(block: &ContentBlock) -> Self {
        match block {
            ContentBlock::ToolUse { id, name, input } => ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            },
            other => unreachable!("not a tool use: {other:?}"),
        }
    }
}

/// One tool result handed back to the model (view over
/// `ContentBlock::ToolResult`). Serde round-trips so Restate can journal it
/// (`ctx.run` output, Phase 3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub content: Vec<ToolResultPart>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(tool_use_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_use_id: tool_use_id.into(),
            content: vec![ToolResultPart::Text { text: text.into() }],
            is_error: false,
        }
    }

    pub fn error(tool_use_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            tool_use_id: tool_use_id.into(),
            content: vec![ToolResultPart::Text {
                text: message.into(),
            }],
            is_error: true,
        }
    }

    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|p| match p {
                ToolResultPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn to_block(&self) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: self.tool_use_id.clone(),
            content: self.content.clone(),
            is_error: self.is_error,
        }
    }
}

/// Successful tool output (errors use [`ToolError`]).
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub text: String,
}

impl ToolOutput {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

/// Tool failures. `Recoverable` goes straight back to the model; `Infra`
/// (sandbox unreachable etc.) is worth a durable retry before becoming an
/// error result (spec §7 retry table).
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    Recoverable(String),
    #[error("infrastructure: {0}")]
    Infra(String),
}

/// Everything a tool execution sees (phase-02 plan).
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub agent_id: String,
    pub sandbox: SandboxHandle,
    pub sandbox_backend: Arc<dyn SandboxBackend>,
    pub artifacts: Arc<dyn ArtifactStore>,
    pub file_reads: FileReadLedger,
    pub todos: TodosCell,
    pub skills: Arc<SkillsIndex>,
}

/// A tool implementation.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;

    /// Validate `args` against [`ToolSpec::input_schema`]; default uses the
    /// `jsonschema` crate (draft 2020-12).
    fn validate(&self, args: &serde_json::Value) -> Result<(), String> {
        let compiled = jsonschema::options()
            .build(&self.spec().input_schema)
            .map_err(|e| format!("invalid tool schema for {}: {e}", self.spec().name))?;
        let msgs: Vec<String> = compiled
            .iter_errors(args)
            .map(|e| format!("{}: {e}", e.instance_path))
            .collect();
        if msgs.is_empty() {
            Ok(())
        } else {
            Err(msgs.join("; "))
        }
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError>;
}

/// Convenience: JSON Schema object with required fields.
pub fn schema_object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}
