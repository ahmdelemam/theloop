//! `escalate_to_plan(reason)` — the main agent's escape hatch to
//! orchestrated mode (phase-05 plan §mode routing).
//!
//! A `Durable` tool (spec §5.1): the dispatch sets a flag on [`LoopState`]
//! in the HANDLER context — never inside a journaled closure. When the
//! current direct run settles, the Session switches to the orchestrated
//! pipeline (Planner → workers → checks → Judge) for the same goal.

use std::time::Duration;

use async_trait::async_trait;

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

#[derive(Debug, Clone)]
pub struct EscalateToPlanTool {
    spec: ToolSpec,
}

impl EscalateToPlanTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "escalate_to_plan".to_string(),
            description: "Hand the current goal to the orchestrated pipeline (Planner decomposes the goal, workers execute the steps, deterministic checks run, then a Judge approves or requests revision). Use when the task is too broad to finish reliably in one loop, or when self-grading is unsafe. Sets the session mode; the switch happens after this loop settles.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "reason": {"type": "string", "description": "Why escalation is needed (recorded for the Planner)"}
                }),
                &["reason"],
            ),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            kind: ToolKind::Durable,
            timeout: Duration::from_secs(10),
            max_output_tokens: 500,
        };
        Self { spec }
    }
}

impl Default for EscalateToPlanTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EscalateToPlanTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        // The flag lives on the LoopState; the durable dispatch path
        // (ToolRegistry::dispatch_durable) is the ONLY caller — a direct
        // execute is a programming error.
        Err(ToolError::Recoverable(
            "escalate_to_plan must be dispatched through the runtime".into(),
        ))
    }
}
