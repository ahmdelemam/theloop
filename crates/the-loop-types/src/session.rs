//! Session wire types (phase-03 plan §state layout): the CLI, the Restate
//! `Session` Virtual Object and the harness header all share these shapes.
//!
//! Everything here is plain serde data — no IO, no provider types. The
//! `LoopStateHeader` is the *small* durable summary; the conversation lives in
//! per-turn `msg:{turn:06}` keys (spec §8 state-size discipline).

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
}

impl UserMessage {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            agent: None,
            overrides: None,
            mode: None,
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
        };
        let json = serde_json::to_string(&msg).unwrap();
        let back: UserMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
        // Plain CLI body shape: `{"text": "..."}`.
        let plain: UserMessage = serde_json::from_str(r#"{"text": "hi"}"#).unwrap();
        assert_eq!(plain.text, "hi");
        assert_eq!(plain.agent, None);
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
        };
        let json = serde_json::to_string(&h).unwrap();
        let back: LoopStateHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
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
