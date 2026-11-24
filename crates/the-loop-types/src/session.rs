//! Session wire types (phase-03 plan §state layout): the CLI, the Restate
//! `Session` Virtual Object and the harness header all share these shapes.
//!
//! Everything here is plain serde data — no IO, no provider types. The
//! `LoopStateHeader` is the *small* durable summary; the conversation lives in
//! per-turn `msg:{turn:06}` keys (spec §8 state-size discipline).

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::events::{AgentEvent, RiskLevel, TaskStatus};
use crate::message::Usage;
use crate::planning::SessionMode;

/// A user submission to a session: the first goal AND every follow-up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UserMessage {
    pub text: String,
    /// Agent profile to run (default `"main"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Per-run overrides (model alias, turn cap). Applied on the first submit
    /// only; persisted in the header so resume honors them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<RunOverrides>,
    /// Execution mode (phase-05 plan §mode routing): `direct` (default, no
    /// Planner) vs `orchestrated` (Planner → workers → checks → Judge). The
    /// main agent can also escalate a direct run via `escalate_to_plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SessionMode>,
    /// Cumulative ceilings for this task (optional). Adopted on the first
    /// submit and persisted with the session; follow-ups inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<TaskBudget>,
}

impl UserMessage {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            agent: None,
            overrides: None,
            mode: None,
            budget: None,
        }
    }
}

/// Per-run overrides carried by [`UserMessage`] (phase-03 plan).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RunOverrides {
    /// Model alias from the registry (e.g. `fast`) — swaps the resolved model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_alias: Option<String>,
    /// Turn cap for this run only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
}

/// Cumulative ceilings for ONE task — the optional `budget` of a
/// [`UserMessage`]. Each `Some` dimension lowers the matching harness
/// `Limits` field (`Limits::cap_with`); a budget never raises a limit, so it
/// can only shorten a run.
///
/// All four dimensions are measured over the whole session, exactly like the
/// values `Limits::check` compares (`LoopState::turn`, `total_tokens()`,
/// priced usage and `started_at`), so a resumed segment or a follow-up sees
/// the same ceiling. The budget is resolved on the FIRST submit and then
/// persisted in [`LoopStateHeader::budget`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct TaskBudget {
    /// Ceiling on completed turns for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// Ceiling on cumulative input + cached + output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    /// Ceiling on cumulative dollars, priced with the active model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Ceiling on wall-clock seconds since the session started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
}

impl TaskBudget {
    /// No dimension set — equivalent to sending no budget at all.
    pub fn is_empty(&self) -> bool {
        self.max_turns.is_none()
            && self.max_total_tokens.is_none()
            && self.max_cost_usd.is_none()
            && self.max_duration_secs.is_none()
    }

    /// Reject a budget that can never be honoured: `0` would stop the loop
    /// before its first turn, and a negative/NaN dollar cap is a caller bug.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_turns == Some(0) {
            return Err("budget `turns` must be greater than zero".to_string());
        }
        if self.max_total_tokens == Some(0) {
            return Err("budget `tokens` must be greater than zero".to_string());
        }
        if self
            .max_cost_usd
            .is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            return Err("budget `cost` must be a positive number of US dollars".to_string());
        }
        if self.max_duration_secs == Some(0) {
            return Err("budget `secs` must be greater than zero".to_string());
        }
        Ok(())
    }
}

impl fmt::Display for TaskBudget {
    /// `turns=20,tokens=150000,cost=1.5,secs=1800` — the `--budget` spec shape
    /// in a fixed key order (status output, logs, errors).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = self.max_turns {
            parts.push(format!("turns={v}"));
        }
        if let Some(v) = self.max_total_tokens {
            parts.push(format!("tokens={v}"));
        }
        if let Some(v) = self.max_cost_usd {
            parts.push(format!("cost={v}"));
        }
        if let Some(v) = self.max_duration_secs {
            parts.push(format!("secs={v}"));
        }
        f.write_str(&parts.join(","))
    }
}

/// Serialized form of a sandbox handle persisted in [`LoopStateHeader`].
/// (`the-loop-types` cannot depend on `the-loop-sandbox`; the sandbox crate
/// provides the conversions.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SandboxHandleWire {
    /// Backend id: `"docker"` | `"local_fs"`.
    pub backend: String,
    /// Backend-specific id: docker container id; local_fs session id.
    pub id: String,
    /// Deterministic name: `tl-{session_id}-{agent_id}` (docker).
    pub name: String,
    pub session_id: String,
    pub agent_id: Option<String>,
    /// Workspace location (`/workspace` in a container; host dir for local_fs).
    pub workspace: String,
}

/// Serialized todo entry (`write_todos` tool) in the header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TodoWire {
    pub text: String,
    /// `pending` | `in_progress` | `done`.
    pub status: String,
}

/// Pending approval in the header (reserved; Phase 9 resolves via awakeables).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PendingApprovalWire {
    pub awakeable_id: String,
    pub action: String,
    pub risk: RiskLevel,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub requested_at: Option<DateTime<Utc>>,
}

/// Payload a shared `approve` handler resolves onto the awakeable.
/// The exclusive handler clears `pending_approval` after it resumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    pub allow: bool,
    pub by: String,
    pub reason: String,
    pub remember: bool,
}

/// The small durable session summary (phase-03 plan §state layout). Written
/// with every checkpoint; the conversation history lives in per-turn
/// `msg:{turn:06}` keys so the journal never rewrites the full history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LoopStateHeader {
    pub status: TaskStatus,
    /// Turns completed so far (next step name is `llm.turn.{turn}`).
    pub turn: u32,
    /// First live turn after compaction or a handoff reset. Older `msg:*`
    /// keys are cleared when this advances.
    pub history_head: u32,
    /// How many LLM compactions this session has done. Three triggers a
    /// handoff reset (spec §6.2).
    #[serde(default)]
    pub compaction_count: u32,
    /// Paths written under `artifacts/{session}/` (large bodies stay on disk).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<crate::subagent::ArtifactRef>,
    pub usage: Usage,
    pub cost_usd: f64,
    /// Journaled session start time — never `Utc::now()` in handler paths.
    pub started_at: Option<DateTime<Utc>>,
    /// Sandbox created at session start; destroyed on Done/Failed/Cancelled.
    pub sandbox: Option<SandboxHandleWire>,
    pub todos: Vec<TodoWire>,
    pub pending_approval: Option<PendingApprovalWire>,
    pub final_answer: Option<String>,
    pub error: Option<String>,
    /// Highest event sequence number in the persisted ring.
    pub event_seq: u64,
    /// Agent profile this session runs (persisted so resume rebuilds it).
    pub agent_id: Option<String>,
    /// Resolved model alias (override or agent default) for resume determinism.
    pub model_alias: Option<String>,
    /// Tool names a person allowed for the rest of this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_allow: Vec<String>,
    /// Cumulative ceilings for this task; adopted from the first submit and
    /// re-read by every later segment and follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<TaskBudget>,
}

/// One entry of the bounded event ring (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RingEntry {
    pub seq: u64,
    pub event: AgentEvent,
}

/// Cap for the persisted event ring (spec §10: last 500).
pub const EVENT_RING_CAP: usize = 500;

/// Bounded ring buffer of [`AgentEvent`]s with monotonic sequence numbers.
/// `events(since)` serves every entry with `seq > since`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRing {
    pub next_seq: u64,
    pub cap: usize,
    pub entries: Vec<RingEntry>,
}

impl Default for EventRing {
    fn default() -> Self {
        Self::new(EVENT_RING_CAP)
    }
}

impl EventRing {
    pub fn new(cap: usize) -> Self {
        Self {
            next_seq: 0,
            cap: cap.max(1),
            entries: Vec::with_capacity(cap.min(64)),
        }
    }

    pub fn push(&mut self, event: AgentEvent) {
        self.next_seq += 1;
        self.entries.push(RingEntry {
            seq: self.next_seq,
            event,
        });
        if self.entries.len() > self.cap {
            self.entries.remove(0);
        }
    }

    pub fn append(&mut self, events: impl IntoIterator<Item = AgentEvent>) {
        for ev in events {
            self.push(ev);
        }
    }

    /// Events with `seq > since`, in ring order.
    pub fn since(&self, since: u64) -> Vec<AgentEvent> {
        self.entries
            .iter()
            .filter(|e| e.seq > since)
            .map(|e| e.event.clone())
            .collect()
    }
}

/// Response of `submit` / `resume` (phase-03 plan).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TurnSummary {
    pub session_id: String,
    pub status: TaskStatus,
    pub turn: u32,
    pub final_answer: Option<String>,
    pub error: Option<String>,
    pub cost_usd: f64,
    pub usage: Usage,
    pub invocation_id: String,
}

/// Response of the shared `status` handler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StatusResponse {
    pub session_id: String,
    pub status: TaskStatus,
    pub turn: u32,
    pub usage: Usage,
    pub cost_usd: f64,
    pub started_at: Option<DateTime<Utc>>,
    pub sandbox: Option<SandboxHandleWire>,
    pub final_answer: Option<String>,
    pub error: Option<String>,
    pub event_seq: u64,
    #[serde(default)]
    pub pending_approval: Option<PendingApprovalWire>,
    /// The task budget in force for this session (persisted in the header).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<TaskBudget>,
}

impl StatusResponse {
    pub fn from_header(session_id: impl Into<String>, h: &LoopStateHeader) -> Self {
        Self {
            session_id: session_id.into(),
            status: h.status,
            turn: h.turn,
            usage: h.usage,
            cost_usd: h.cost_usd,
            started_at: h.started_at,
            sandbox: h.sandbox.clone(),
            final_answer: h.final_answer.clone(),
            error: h.error.clone(),
            event_seq: h.event_seq,
            pending_approval: h.pending_approval.clone(),
            budget: h.budget,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            TaskStatus::Done | TaskStatus::Incomplete | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }
}

/// Restate `POST .../submit/send` response, as consumed by the CLI
/// (spec §9.4). Only the invocation id is needed; `status` is informational.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SendResponse {
    pub invocation_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::AgentEvent;

    #[test]
    fn user_message_roundtrip() {
        let msg = UserMessage {
            text: "build a thing".into(),
            agent: Some("main".into()),
            overrides: Some(RunOverrides {
                model_alias: Some("fast".into()),
                max_turns: Some(3),
            }),
            mode: Some(SessionMode::Direct),
            budget: Some(TaskBudget {
                max_turns: Some(5),
                max_cost_usd: Some(0.5),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let back: UserMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
        // Plain CLI body shape: `{"text": "..."}`.
        let plain: UserMessage = serde_json::from_str(r#"{"text": "hi"}"#).unwrap();
        assert_eq!(plain.text, "hi");
        assert_eq!(plain.agent, None);
        assert_eq!(plain.budget, None);
    }

    #[test]
    fn task_budget_serde_is_partial_strict_and_compact() {
        let empty: TaskBudget = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());

        let partial: TaskBudget =
            serde_json::from_str(r#"{"max_total_tokens":5000,"max_cost_usd":0.25}"#).unwrap();
        assert_eq!(partial.max_total_tokens, Some(5000));
        assert_eq!(partial.max_cost_usd, Some(0.25));
        assert_eq!(partial.max_turns, None);
        assert!(!partial.is_empty());

        // Unset dimensions never serialize (the durable header stays small).
        assert_eq!(
            serde_json::to_string(&partial).unwrap(),
            r#"{"max_total_tokens":5000,"max_cost_usd":0.25}"#
        );
        // A typo'd key is an error, not a silently ignored cap.
        assert!(serde_json::from_str::<TaskBudget>(r#"{"tokens":5}"#).is_err());
    }

    #[test]
    fn task_budget_validate_rejects_unusable_values() {
        let bad = [
            (
                TaskBudget {
                    max_turns: Some(0),
                    ..Default::default()
                },
                "turns",
            ),
            (
                TaskBudget {
                    max_total_tokens: Some(0),
                    ..Default::default()
                },
                "tokens",
            ),
            (
                TaskBudget {
                    max_cost_usd: Some(0.0),
                    ..Default::default()
                },
                "cost",
            ),
            (
                TaskBudget {
                    max_cost_usd: Some(-1.0),
                    ..Default::default()
                },
                "cost",
            ),
            (
                TaskBudget {
                    max_cost_usd: Some(f64::NAN),
                    ..Default::default()
                },
                "cost",
            ),
            (
                TaskBudget {
                    max_duration_secs: Some(0),
                    ..Default::default()
                },
                "secs",
            ),
        ];
        for (budget, key) in bad {
            let err = budget.validate().unwrap_err();
            assert!(err.contains(key), "{err} must name `{key}`");
        }
        assert!(TaskBudget::default().validate().is_ok());
        assert!(
            TaskBudget {
                max_turns: Some(1),
                max_cost_usd: Some(0.01),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn task_budget_display_uses_the_cli_spec_shape() {
        let b = TaskBudget {
            max_turns: Some(20),
            max_total_tokens: Some(150_000),
            max_cost_usd: Some(1.5),
            max_duration_secs: Some(1800),
        };
        assert_eq!(b.to_string(), "turns=20,tokens=150000,cost=1.5,secs=1800");
        assert_eq!(TaskBudget::default().to_string(), "");
        assert_eq!(
            TaskBudget {
                max_total_tokens: Some(7),
                ..Default::default()
            }
            .to_string(),
            "tokens=7"
        );
    }

    #[test]
    fn header_roundtrip_with_sandbox() {
        let h = LoopStateHeader {
            status: TaskStatus::Running,
            turn: 7,
            history_head: 0,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 3,
                ..Default::default()
            },
            cost_usd: 0.001,
            started_at: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
            sandbox: Some(SandboxHandleWire {
                backend: "docker".into(),
                id: "abc123".into(),
                name: "tl-sess-1-main".into(),
                session_id: "sess-1".into(),
                agent_id: Some("main".into()),
                workspace: "/workspace".into(),
            }),
            todos: vec![TodoWire {
                text: "write tests".into(),
                status: "pending".into(),
            }],
            pending_approval: None,
            final_answer: None,
            error: None,
            event_seq: 42,
            agent_id: Some("main".into()),
            model_alias: Some("main".into()),
            compaction_count: 0,
            artifact_refs: Vec::new(),
            session_allow: vec!["shell".into()],
            budget: Some(TaskBudget {
                max_total_tokens: Some(50_000),
                max_cost_usd: Some(2.0),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&h).unwrap();
        let back: LoopStateHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
        assert_eq!(
            StatusResponse::from_header("sess-1", &back).budget,
            h.budget
        );
    }

    #[test]
    fn event_ring_caps_at_500_and_serves_since() {
        let mut ring = EventRing::new(EVENT_RING_CAP);
        for i in 0..600u64 {
            ring.push(AgentEvent::TurnStarted { turn: i as u32 });
        }
        assert_eq!(ring.next_seq, 600);
        assert_eq!(ring.entries.len(), EVENT_RING_CAP);
        // First kept entry is seq 101 (600-500+1): evicted 1..=100.
        assert_eq!(ring.entries[0].seq, 101);
        // since(500) → seq 501..=600 → 100 events.
        let recent = ring.since(500);
        assert_eq!(recent.len(), 100);
        // since(600) → nothing new.
        assert!(ring.since(600).is_empty());
    }
}
