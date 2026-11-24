//! Loop state: messages, usage, todos, file-read ledger, doom-loop detector
//! (phase-02 plan; agent-loop-spec §3/§8).
//!
//! Determinism: every collection that reaches prompts or persisted state uses
//! ordered maps (`BTreeMap`/`Vec`), never `HashMap` iteration (spec §8).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use the_loop_types::{LoopStateHeader, Message, TaskStatus, TodoWire, Usage};

use crate::limits::Limits;
use crate::tools::ToolUse;

/// One todo entry (write_todos tool, rendered into the tail reminder).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub text: String,
    /// `pending` | `in_progress` | `done`.
    pub status: String,
}

impl From<&TodoItem> for TodoWire {
    fn from(t: &TodoItem) -> Self {
        Self {
            text: t.text.clone(),
            status: t.status.clone(),
        }
    }
}

impl From<&TodoWire> for TodoItem {
    fn from(t: &TodoWire) -> Self {
        Self {
            text: t.text.clone(),
            status: t.status.clone(),
        }
    }
}

/// Shared, interior-mutable todo list: the loop owns [`LoopState::todos`] and
/// syncs it through the `ToolContext` for each batch.
#[derive(Debug, Clone, Default)]
pub struct TodosCell(Arc<Mutex<Vec<TodoItem>>>);

impl TodosCell {
    pub fn new(items: Vec<TodoItem>) -> Self {
        Self(Arc::new(Mutex::new(items)))
    }

    pub fn set(&self, items: Vec<TodoItem>) {
        *self.0.lock().expect("todos lock poisoned") = items;
    }

    pub fn get(&self) -> Vec<TodoItem> {
        self.0.lock().expect("todos lock poisoned").clone()
    }
}

/// Stale-read guard: `read_file` records the content hash of every file it
/// returns; `edit_file`/`write_file` reject edits when the on-disk hash no
/// longer matches the model's last read (phase-02 plan risks table).
#[derive(Debug, Clone, Default)]
pub struct FileReadLedger(Arc<Mutex<BTreeMap<String, String>>>);

impl FileReadLedger {
    pub fn record(&self, path: &str, hash: &str) {
        self.0
            .lock()
            .expect("file-read ledger lock poisoned")
            .insert(path.to_string(), hash.to_string());
    }

    /// Last recorded hash for `path`, if any.
    pub fn hash(&self, path: &str) -> Option<String> {
        self.0
            .lock()
            .expect("file-read ledger lock poisoned")
            .get(path)
            .cloned()
    }

    /// sha256 of raw bytes, hex-encoded.
    pub fn digest(content: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content);
        format!("{:x}", hasher.finalize())
    }
}

/// Detects "same tool calls every turn" loops (spec §4: warn at
/// `doom_loop_warn`, wrap up at `doom_loop_stop`).
#[derive(Debug, Clone, Default)]
pub struct DoomLoopDetector {
    prev: Option<Vec<(String, u64)>>,
    streak: u32,
    warned: bool,
    stopped: bool,
}

/// FNV-1a 64-bit over the canonical JSON of a value — deterministic across
/// runs and replays (spec §8; never `std` `Hasher` defaults with random keys).
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Verdict of observing one turn's tool uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoomVerdict {
    None,
    /// Repeated `doom_loop_warn` times — inject a warning message.
    Warn,
    /// Repeated `doom_loop_stop` times — wrap up.
    Stop,
}

impl DoomLoopDetector {
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn streak(&self) -> u32 {
        self.streak
    }

    pub fn observe(&mut self, uses: &[ToolUse], limits: &Limits) -> DoomVerdict {
        if self.stopped {
            return DoomVerdict::Stop;
        }
        if uses.is_empty() {
            return DoomVerdict::None;
        }
        let signature: Vec<(String, u64)> = uses
            .iter()
            .map(|u| {
                let json = serde_json::to_string(&u.input).unwrap_or_default();
                (u.name.clone(), fnv1a64(json.as_bytes()))
            })
            .collect();
        let repeated = self.prev.as_ref() == Some(&signature);
        self.prev = Some(signature);
        if repeated {
            self.streak += 1;
        } else {
            self.streak = 1;
            self.warned = false;
        }
        if self.streak >= limits.doom_loop_stop {
            self.stopped = true;
            DoomVerdict::Stop
        } else if self.streak >= limits.doom_loop_warn && !self.warned {
            self.warned = true;
            DoomVerdict::Warn
        } else {
            DoomVerdict::None
        }
    }
}

/// Mutable state of one agent loop run (spec §3).
#[derive(Debug, Clone)]
pub struct LoopState {
    pub session_id: String,
    pub agent_id: String,
    /// Conversation history. The system prompt is NOT a message here — it is
    /// frozen separately in [`LoopState::system_prompt`] and sent as the
    /// request `system` field (cache-stable prefix, spec §6.1).
    pub messages: Vec<Message>,
    /// Turn number each message was appended at (parallel to `messages`).
    pub message_turn: Vec<u32>,
    /// Frozen once per session; byte-stable across turns.
    pub system_prompt: String,
    pub status: TaskStatus,
    pub turn: u32,
    /// Cumulative usage across all LLM calls.
    pub usage: Usage,
    /// Input tokens of the last LLM call (provider-reported; spec §6.2).
    pub last_input_tokens: u64,
    /// `messages.len()` at the last LLM call (delta estimate window).
    pub last_call_len: usize,
    pub todos: Vec<TodoItem>,
    pub file_reads: FileReadLedger,
    /// Session start time, taken from `rt.now()` (deterministic).
    pub started_at: DateTime<Utc>,
    pub stop_hook_retries: u32,
    pub doom: DoomLoopDetector,
    /// Truncation retry bookkeeping (spec §4 MaxTokens row).
    pub max_tokens_retry: u8,
    /// Turn at which tool results were last cleared (stage 2 cadence).
    pub last_clear_turn: u32,
    /// Final answer of a `Done` run (set by the Phase 3 settle path; kept in
    /// the durable header).
    pub final_answer: Option<String>,
    /// Terminal error message (Failed/Cancelled; same purpose).
    pub error: Option<String>,
    /// Resolved model alias this session runs with (override or agent
    /// default); persisted so resume rebuilds the same loop.
    pub model_alias: Option<String>,
    /// Subagent spawn depth (phase-04 plan §recursion policy): 0 for session
    /// agents, parent depth + 1 for children. `spawn_subagent` is denied when
    /// `depth >= max_spawn_depth`.
    pub depth: u32,
    /// Set by the `escalate_to_plan` durable tool (phase-05): the Session
    /// switches to the orchestrated pipeline when the current direct run
    /// settles. Invocation-scoped in v1 (not persisted in the header — an
    /// escalated run completes within one invocation).
    pub orchestrate: bool,
    /// First live turn after compaction or a handoff reset.
    pub history_head: u32,
    /// LLM compactions in this session (spec §6.2). Reset by a handoff.
    pub compaction_count: u32,
    /// Artifact paths for this session (bodies live on disk).
    pub artifact_refs: Vec<the_loop_types::ArtifactRef>,
    /// Tool names approved for the rest of the session ("always allow").
    pub session_allow: BTreeSet<String>,
    /// Cumulative task budget adopted from the first submit; persisted in the
    /// header so segments and follow-ups honour the same ceiling.
    pub budget: Option<the_loop_types::TaskBudget>,
}

impl LoopState {
    pub fn new(
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            agent_id: agent_id.into(),
            messages: Vec::new(),
            message_turn: Vec::new(),
            system_prompt: String::new(),
            status: TaskStatus::Pending,
            turn: 0,
            usage: Usage::default(),
            last_input_tokens: 0,
            last_call_len: 0,
            todos: Vec::new(),
            file_reads: FileReadLedger::default(),
            started_at: now,
            stop_hook_retries: 0,
            doom: DoomLoopDetector::default(),
            max_tokens_retry: 0,
            last_clear_turn: 0,
            final_answer: None,
            error: None,
            model_alias: None,
            depth: 0,
            orchestrate: false,
            history_head: 0,
            compaction_count: 0,
            artifact_refs: Vec::new(),
            session_allow: BTreeSet::new(),
            budget: None,
        }
    }

    /// Replace conversation history and drop the durable window back to
    /// `turn` (phase 6 handoff / compaction). The caller bumps
    /// `compaction_count` when this is a summary, not a handoff.
    pub fn replace_history(&mut self, messages: Vec<Message>) {
        self.history_head = self.turn;
        self.messages = messages;
        self.message_turn = vec![self.turn; self.messages.len()];
        self.last_call_len = 0;
        self.last_input_tokens = 0;
    }

    /// Fresh state for a subagent invocation (phase-04 plan §execute): the
    /// session id IS the subagent id (one run per invocation — the `Worker`
    /// holds no K/V state), the depth comes from the handoff.
    pub fn new_subagent(
        handoff: &the_loop_types::SubagentHandoff,
        agent_id: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Self {
        let mut st = Self::new(&handoff.subagent_id, agent_id, now);
        st.depth = handoff.depth;
        st
    }

    /// Append a message, recording its turn (used by stage-2 clearing).
    pub fn push(&mut self, msg: Message) {
        self.message_turn.push(self.turn);
        self.messages.push(msg);
    }

    /// Cumulative input+output tokens (spec §11 budget).
    pub fn total_tokens(&self) -> u64 {
        self.usage.input_tokens + self.usage.cached_input_tokens + self.usage.output_tokens
    }

    /// Serialize the small durable header (phase-03 plan §state layout). The
    /// conversation is NOT embedded — it lives in per-turn `msg:{turn:06}`
    /// keys. `cost_usd` comes from the caller (it knows the agent price);
    /// `sandbox` and `event_seq` are injected by the Restate state store.
    pub fn header(&self, cost_usd: f64) -> LoopStateHeader {
        LoopStateHeader {
            status: self.status,
            turn: self.turn,
            history_head: self.history_head,
            compaction_count: self.compaction_count,
            artifact_refs: self.artifact_refs.clone(),
            session_allow: self.session_allow.iter().cloned().collect(),
            usage: self.usage,
            cost_usd,
            started_at: Some(self.started_at),
            sandbox: None,
            todos: self.todos.iter().map(Into::into).collect(),
            pending_approval: None,
            final_answer: self.final_answer.clone(),
            error: self.error.clone(),
            event_seq: 0,
            agent_id: Some(self.agent_id.clone()),
            model_alias: self.model_alias.clone(),
            budget: self.budget,
        }
    }

    /// Apply a loaded durable header onto a fresh [`LoopState`] (Restate load
    /// path). Message history is attached separately from the `msg:*` keys.
    pub fn apply_header(&mut self, h: &LoopStateHeader) {
        self.status = h.status;
        self.turn = h.turn;
        self.history_head = h.history_head;
        self.compaction_count = h.compaction_count;
        self.artifact_refs = h.artifact_refs.clone();
        self.session_allow = h.session_allow.iter().cloned().collect();
        self.usage = h.usage;
        self.todos = h.todos.iter().map(Into::into).collect();
        self.final_answer = h.final_answer.clone();
        self.error = h.error.clone();
        self.model_alias = h.model_alias.clone();
        self.budget = h.budget;
        if let Some(t) = h.started_at {
            self.started_at = t;
        }
    }
}
