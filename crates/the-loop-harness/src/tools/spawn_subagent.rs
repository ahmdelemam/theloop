//! `spawn_subagent` — the Agent tool (phase-04 plan): delegates a bounded
//! subtask to a specialist agent and returns only its summary.
//!
//! This tool is `ToolKind::Durable`: its `execute` is NEVER called. The
//! registry's dispatch path builds the [`SubagentHandoff`] from the parent's
//! loop state and routes it through the runtime
//! (`ctx.service_client::<WorkerClient>().execute(handoff).call()`) — Restate
//! forbids context calls inside `ctx.run` closures (spec §5.1).

use std::time::Duration;

use async_trait::async_trait;

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec,
};

/// Timeout for the whole child run (bounded by agent `max_turns`).
pub const SPAWN_TIMEOUT: Duration = Duration::from_secs(900);

/// Build the `spawn_subagent` wire schema: the `agent_type` enum comes from
/// the loaded `config/agents.yaml` so the parent model can only pick defined
/// specialists (phase-04 plan §spawn_subagent).
pub fn spawn_schema(agent_types: &[String]) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "agent_type": {
                "type": "string",
                "enum": agent_types,
                "description": "Specialist agent to delegate to (from config/agents.yaml)."
            },
            "task": {
                "type": "string",
                "description": "Self-contained subtask description. The subagent returns a summary only."
            }
        },
        "required": ["agent_type", "task"],
        "additionalProperties": false
    })
}

/// Spec-only tool. The registry intercepts `kind == Durable` before any
/// `execute` call — reaching here is a bug, so it fails loudly.
pub struct SpawnSubagentTool {
    spec: ToolSpec,
}

impl SpawnSubagentTool {
    pub fn new(agent_types: &[String]) -> Self {
        let spec = ToolSpec {
            name: "spawn_subagent".to_string(),
            description: "Delegate a self-contained subtask to a specialist subagent (explore/implement/general). \
                Use for bounded, independent work: searching the codebase, writing one component, research. \
                The subagent runs in an isolated loop with restricted tools and returns a SUMMARY ONLY — \
                use it to keep your context small, not to ask questions. Not available inside subagents."
                .to_string(),
            input_schema: spawn_schema(agent_types),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            kind: ToolKind::Durable,
            timeout: SPAWN_TIMEOUT,
            max_output_tokens: 8_000,
        };
        Self { spec }
    }
}

#[async_trait]
impl Tool for SpawnSubagentTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Infra(
            "spawn_subagent is a durable tool — it must be dispatched by the runtime, never executed directly"
                .to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_enum_comes_from_agent_types() {
        let schema = spawn_schema(&["explore".into(), "implement".into()]);
        let enum_ = &schema["properties"]["agent_type"]["enum"];
        assert_eq!(enum_, &serde_json::json!(["explore", "implement"]));
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("agent_type")));
        assert!(required.contains(&serde_json::json!("task")));
    }
}
