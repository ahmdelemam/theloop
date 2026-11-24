//! Canonical agent events and statuses (agent-loop-spec §10).
//!
//! Shared by the harness (emit) and the CLI (watch/status). Deterministic
//! serde tags (lowercase) matching the crate conventions in `message.rs`.

use serde::{Deserialize, Serialize};

use crate::message::Usage;

/// Lifecycle status of a run (spec §4 final-status column). `Idle` is the
/// default for a session with no submission yet (phase-03 plan §state layout);
/// `AwaitingApproval` is reserved for Phase 9 approvals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    /// No user message submitted yet.
    #[default]
    Idle,
    Pending,
    Running,
    AwaitingApproval,
    Done,
    Incomplete,
    Failed,
    Cancelled,
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                TaskStatus::Idle => "idle",
                TaskStatus::Pending => "pending",
                TaskStatus::Running => "running",
                TaskStatus::AwaitingApproval => "awaiting_approval",
                TaskStatus::Done => "done",
                TaskStatus::Incomplete => "incomplete",
                TaskStatus::Failed => "failed",
                TaskStatus::Cancelled => "cancelled",
            }
        )
    }
}

/// Approval risk level for [`AgentEvent::ApprovalRequested`] (spec §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    #[default]
    Low,
    Medium,
    High,
}

impl std::fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                RiskLevel::Low => "low",
                RiskLevel::Medium => "medium",
                RiskLevel::High => "high",
            }
        )
    }
}

/// How a subagent finished (spec §10; spawning lands in Phase 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Success,
    Incomplete,
    Failed,
    Cancelled,
}

impl std::fmt::Display for SubagentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                SubagentStatus::Success => "success",
                SubagentStatus::Incomplete => "incomplete",
                SubagentStatus::Failed => "failed",
                SubagentStatus::Cancelled => "cancelled",
            }
        )
    }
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
        /// Readable thinking for this turn. Absent on older events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_message_without_thinking_still_parses() {
        let event: AgentEvent =
            serde_json::from_str(r#"{"type":"assistantmessage","turn":2,"text_preview":"done"}"#)
                .unwrap();
        assert_eq!(
            event,
            AgentEvent::AssistantMessage {
                turn: 2,
                text_preview: "done".into(),
                thinking: None,
            }
        );
    }
}
