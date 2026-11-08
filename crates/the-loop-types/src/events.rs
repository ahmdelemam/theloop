//! Canonical agent events and statuses (agent-loop-spec §10).
//!
//! Shared by the harness (emit) and the CLI (watch/status). Deterministic
//! serde tags (lowercase) matching the crate conventions in `message.rs`.

use serde::{Deserialize, Serialize};

use crate::message::Usage;

/// Lifecycle status of a run (spec §4 final-status column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Pending,
    Running,
    Done,
    Incomplete,
    Failed,
    Cancelled,
}

/// Approval risk level for [`AgentEvent::ApprovalRequested`] (spec §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

/// How a subagent finished (spec §10; spawning lands in Phase 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Completed,
    Failed,
    Cancelled,
}

/// Bounded event stream fed to the CLI watcher (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum AgentEvent {
    TurnStarted {
        turn: u32,
    },
    AssistantMessage {
        turn: u32,
        text_preview: String,
    },
    ToolStarted {
        id: String,
        name: String,
        input_preview: String,
    },
    ToolFinished {
        id: String,
        is_error: bool,
        duration_ms: u64,
        output_preview: String,
    },
    ApprovalRequested {
        awakeable_id: String,
        action: String,
        risk: RiskLevel,
    },
    SubagentStarted {
        subagent_id: String,
        agent_type: String,
    },
    SubagentFinished {
        subagent_id: String,
        status: SubagentStatus,
    },
    Compacted {
        before_tokens: u64,
        after_tokens: u64,
    },
    Usage {
        turn: u32,
        usage: Usage,
        cost_usd: f64,
    },
    Finished {
        status: TaskStatus,
    },
}
