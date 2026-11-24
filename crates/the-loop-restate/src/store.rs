//! Durable state layout (phase-03 plan §state layout, spec §8):
//!
//! | Key            | Type             | Written          | Why |
//! |----------------|------------------|------------------|-----|
//! | `loop_state`   | `LoopStateHeader`| every checkpoint | small header — status, turn, usage, budgets, todos, sandbox handle |
//! | `msg:{turn:06}`| `Vec<Message>`   | once per turn    | that turn's messages — never rewritten (no full-history rewrite per turn) |
//! | `events`       | `EventRing`      | per checkpoint   | bounded ring (cap 500), `events(since)` for CLI watch |
//!
//! The K/V access goes through the small [`StateKv`] port so the same
//! load/checkpoint logic is unit-testable against an in-memory mock without a
//! live `ObjectContext`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use the_loop_harness::LoopState;
use the_loop_types::{AgentEvent, EventRing, LoopStateHeader, Message, SandboxHandleWire};

/// Minimal state K/V port: `ObjectContext` implements it; tests use a mock.
#[async_trait::async_trait]
pub trait StateKv: Send + Sync {
    /// Read a state key (missing key → `None`).
    async fn get_state<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &str,
    ) -> Result<Option<T>, String>;

    /// Write a state key (journaled by Restate; sync in the SDK).
    fn set_state<T: Serialize + Send + Sync + 'static>(&self, key: &str, value: T);

    /// Drop a state key (journaled). Used when compaction advances `history_head`.
    fn clear_state(&self, key: &str);
}

#[async_trait::async_trait]
impl<'ctx> StateKv for restate_sdk::prelude::ObjectContext<'ctx> {
    async fn get_state<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &str,
    ) -> Result<Option<T>, String> {
        let wrapped: Option<restate_sdk::prelude::Json<T>> =
            restate_sdk::prelude::ContextReadState::get::<restate_sdk::prelude::Json<T>>(self, key)
                .await
                .map_err(|e| e.to_string())?;
        Ok(wrapped.map(|j| j.into_inner()))
    }

    fn set_state<T: Serialize + Send + Sync + 'static>(&self, key: &str, value: T) {
        restate_sdk::prelude::ContextWriteState::set(self, key, restate_sdk::prelude::Json(value));
    }

    fn clear_state(&self, key: &str) {
        restate_sdk::prelude::ContextWriteState::clear(self, key);
    }
}

/// Load a [`LoopState`] from K/V: the small header + live `msg:*` keys in
/// turn order. Fresh sessions (no header yet) get a default `Idle` state.
///
/// `default_agent` is used only when the header carries no agent (fresh
/// session); `now` comes from a journaled step (never `Utc::now()` here).
pub async fn load_state<K: StateKv + ?Sized>(
    kv: &K,
    session_id: &str,
    default_agent: &str,
    now: DateTime<Utc>,
) -> Result<(LoopState, LoopStateHeader), String> {
    let header: LoopStateHeader = kv.get_state("loop_state").await?.unwrap_or_default();
    let agent = header
        .agent_id
        .clone()
        .unwrap_or_else(|| default_agent.to_string());
    let mut st = LoopState::new(session_id, agent, header.started_at.unwrap_or(now));
    st.apply_header(&header);
    // Conversation from per-turn keys, in turn order (spec §8).
    for turn in header.history_head..=header.turn {
        let key = format!("msg:{turn:06}");
        if let Some(msgs) = kv.get_state::<Vec<Message>>(&key).await? {
            for m in msgs {
                st.message_turn.push(turn);
                st.messages.push(m);
            }
        }
    }
    Ok((st, header))
}

/// Write one checkpoint: the appended messages under `msg:{turn:06}` (never
/// rewritten), the bounded events ring, and the small `loop_state` header.
///
/// Deterministic: per-turn keys are indexed by `st.turn` (monotonic across
/// the run); pending events are sorted by a canonical key before appending,
/// so parallel tool batches produce the same ring on replay.
///
/// Returns the new message watermark (messages already persisted).
pub fn checkpoint_state<K: StateKv + ?Sized>(
    kv: &K,
    st: &LoopState,
    watermark: &mut usize,
    pending: Vec<AgentEvent>,
    ring: &mut EventRing,
    handle: Option<SandboxHandleWire>,
    cost_usd: f64,
) {
    // A handoff/compaction shortens history. Drop the old window so the
    // next load starts at `history_head` (phase 6).
    if *watermark > st.messages.len() {
        *watermark = 0;
        for turn in 0..st.history_head {
            kv.clear_state(&format!("msg:{turn:06}"));
        }
    }

    // 1. This turn's messages — one key, written once.
    let slice: Vec<Message> = st.messages[*watermark..].to_vec();
    if !slice.is_empty() {
        kv.set_state(&format!("msg:{:06}", st.turn), slice);
    }
    *watermark = st.messages.len();

    // 2. Events ring (deterministic order — see module docs).
    if !pending.is_empty() {
        let mut sorted = pending;
        sorted.sort_by_key(event_ord);
        ring.append(sorted);
        kv.set_state("events", ring.clone());
    }

    // 3. Small header — status, turn, usage, todos, sandbox, event cursor.
    let mut header = st.header(cost_usd);
    header.sandbox = handle;
    header.event_seq = ring.next_seq;
    kv.set_state("loop_state", header);
}

/// Canonical event ordering: variant first, then canonical JSON. Both runs
/// and replays use it, so the ring is byte-deterministic (spec §8).
fn event_ord(ev: &AgentEvent) -> (u8, String) {
    let tag = match ev {
        AgentEvent::TurnStarted { .. } => 0,
        AgentEvent::AssistantMessage { .. } => 1,
        AgentEvent::ToolStarted { .. } => 2,
        AgentEvent::ToolFinished { .. } => 3,
        AgentEvent::ApprovalRequested { .. } => 4,
        AgentEvent::SubagentStarted { .. } => 5,
        AgentEvent::SubagentFinished { .. } => 6,
        AgentEvent::Compacted { .. } => 7,
        AgentEvent::Usage { .. } => 8,
        AgentEvent::Finished { .. } => 9,
    };
    (tag, serde_json::to_string(ev).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use the_loop_harness::TodoItem;
    use the_loop_types::{ContentBlock, Role, SandboxHandleWire, TaskStatus, TodoWire};

    /// In-memory StateKv recording how many times each key was written.
    pub struct MockKv {
        pub values: Mutex<BTreeMap<String, serde_json::Value>>,
        pub write_counts: Mutex<BTreeMap<String, u32>>,
    }

    impl Default for MockKv {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MockKv {
        pub fn new() -> Self {
            Self {
                values: Mutex::new(BTreeMap::new()),
                write_counts: Mutex::new(BTreeMap::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl StateKv for MockKv {
        async fn get_state<T: DeserializeOwned + Send + 'static>(
            &self,
            key: &str,
        ) -> Result<Option<T>, String> {
            let v = self.values.lock().unwrap().get(key).cloned();
            match v {
                None => Ok(None),
                Some(json) => serde_json::from_value(json)
                    .map(Some)
                    .map_err(|e| e.to_string()),
            }
        }

        fn set_state<T: Serialize + Send + Sync + 'static>(&self, key: &str, value: T) {
            let json = serde_json::to_value(&value).unwrap();
            self.values.lock().unwrap().insert(key.to_string(), json);
            *self
                .write_counts
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert(0) += 1;
        }

        fn clear_state(&self, key: &str) {
            self.values.lock().unwrap().remove(key);
        }
    }

    fn demo_messages(text: &str) -> Vec<Message> {
        vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: text.into() }],
            },
            Message::tool_results(vec![ContentBlock::tool_result("t1", "ok", false)]),
        ]
    }

    fn demo_state(session: &str, turn: u32) -> LoopState {
        let mut st = LoopState::new(session, "main", Utc::now());
        st.turn = turn;
        st.status = TaskStatus::Running;
        st.todos = vec![TodoItem {
            text: "write tests".into(),
            status: "pending".into(),
        }];
        st
    }

    /// Sync helper: load state through a current-thread runtime.
    fn load_sync(kv: &MockKv, session: &str) -> (LoopState, LoopStateHeader) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { load_state(kv, session, "main", Utc::now()).await.unwrap() })
    }

    #[test]
    fn checkpoint_persists_the_task_budget() {
        let kv = MockKv::new();
        let mut st = demo_state("sess-budget", 1);
        st.budget = Some(the_loop_types::TaskBudget {
            max_total_tokens: Some(5_000),
            max_cost_usd: Some(0.5),
            ..Default::default()
        });
        let mut watermark = 0usize;
        let mut ring = EventRing::default();
        checkpoint_state(&kv, &st, &mut watermark, vec![], &mut ring, None, 0.0);

        let (loaded, header) = load_sync(&kv, "sess-budget");
        assert_eq!(header.budget, st.budget);
        assert_eq!(loaded.budget, st.budget);
    }

    #[test]
    fn per_turn_keys_never_rewritten_and_grow_linearly() {
        // Simulate 40 turns of checkpoints; assert one write per msg key,
        // constant per-turn payload size, and bounded header size — the
        // `journal_size_bounded` property (per-turn journal growth is
        // independent of the turn number; no full-history rewrite).
        let kv = MockKv::new();
        let mut watermark = 0usize;
        let mut ring = EventRing::default();
        let turn_payload = demo_messages("assistant output of constant length");

        let mut st = demo_state("sess-journal", 1);
        st.messages.push(Message::user("goal"));
        for turn in 1..=40u32 {
            st.turn = turn;
            for m in &turn_payload {
                st.messages.push(m.clone());
            }
            checkpoint_state(
                &kv,
                &st,
                &mut watermark,
                vec![AgentEvent::TurnStarted { turn }],
                &mut ring,
                None,
                0.0,
            );
        }

        let counts = kv.write_counts.lock().unwrap().clone();
        // Every turn key written exactly once — never rewritten.
        for turn in 1..=40u32 {
            assert_eq!(
                counts.get(&format!("msg:{turn:06}")).copied().unwrap_or(0),
                1,
                "msg key for turn {turn} must be written exactly once"
            );
        }
        // Per-turn payload size is constant across turns (the first key also
        // carries the initial user goal, so compare from turn 2 onward).
        let values = kv.values.lock().unwrap();
        let second = values["msg:000002"].to_string().len();
        let last = values["msg:000040"].to_string().len();
        assert_eq!(second, last, "per-turn payload size must not grow");
        // The header stays small and turn-number-independent (a few digits of
        // growth for the `turn` field at most).
        let header1: LoopStateHeader =
            serde_json::from_value(values["loop_state"].clone()).unwrap();
        assert!(header1.turn == 40);
        let header_json_len = values["loop_state"].to_string().len();
        assert!(
            header_json_len < 1024,
            "header must be small, got {header_json_len} bytes"
        );
        // Total K/V bytes grow linearly with turns (per-turn key × turns),
        // not quadratically (which a full-history rewrite would cause).
        let total: usize = values.values().map(|v| v.to_string().len()).sum();
        let per_turn = (second + 64) as i64; // msg payload + header + ring amortized
        let linear_estimate = per_turn * 40;
        assert!(
            (total as i64) < linear_estimate * 2,
            "total state must grow ~linearly: {total} bytes"
        );
        assert_eq!(ring.next_seq, 40);
    }

    #[test]
    fn load_restores_header_messages_and_todos() {
        let kv = MockKv::new();
        let mut watermark = 0usize;
        let mut ring = EventRing::default();
        let handle = SandboxHandleWire {
            backend: "local_fs".into(),
            id: "sess-load".into(),
            name: "sess-load".into(),
            session_id: "sess-load".into(),
            agent_id: Some("main".into()),
            workspace: "/tmp/ws".into(),
        };

        // Turn 1: user goal + assistant reply.
        let mut st = demo_state("sess-load", 1);
        st.messages.push(Message::user("hello"));
        st.messages
            .push(Message::assistant(vec![ContentBlock::Text {
                text: "hi there".into(),
            }]));
        st.status = TaskStatus::Done;
        st.final_answer = Some("hi there".into());
        st.model_alias = Some("fast".into());
        checkpoint_state(
            &kv,
            &st,
            &mut watermark,
            vec![],
            &mut ring,
            Some(handle.clone()),
            0.5,
        );

        // Load in a fresh "invocation".
        let (loaded, header) = load_sync(&kv, "sess-load");
        assert_eq!(header.turn, 1);
        assert_eq!(header.status, TaskStatus::Done);
        assert_eq!(header.final_answer.as_deref(), Some("hi there"));
        assert_eq!(header.sandbox, Some(handle));
        assert_eq!(header.model_alias.as_deref(), Some("fast"));
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].text(), Some("hello"));
        assert_eq!(loaded.messages[1].text(), Some("hi there"));
        assert_eq!(loaded.todos.len(), 1);
        assert_eq!(loaded.final_answer.as_deref(), Some("hi there"));
        assert_eq!(loaded.model_alias.as_deref(), Some("fast"));
    }

    #[test]
    fn header_serde_roundtrip_via_kv() {
        let kv = MockKv::new();
        let st = demo_state("sess-serde", 3);
        kv.set_state("loop_state", st.header(0.25));
        let back: LoopStateHeader = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { kv.get_state("loop_state").await.unwrap().unwrap() });
        assert_eq!(back.turn, 3);
        assert_eq!(back.status, TaskStatus::Running);
        assert_eq!(back.agent_id.as_deref(), Some("main"));
        assert_eq!(
            back.todos,
            vec![TodoWire {
                text: "write tests".into(),
                status: "pending".into()
            }]
        );
    }

    #[test]
    fn event_ring_is_bounded_and_serves_since() {
        let kv = MockKv::new();
        let mut ring = EventRing::new(3);
        let mut watermark = 0usize;
        for i in 0..5u32 {
            let mut st = demo_state("sess-ring", i + 1);
            st.messages.push(Message::user("x"));
            checkpoint_state(
                &kv,
                &st,
                &mut watermark,
                vec![AgentEvent::TurnStarted { turn: i }],
                &mut ring,
                None,
                0.0,
            );
        }
        assert_eq!(ring.next_seq, 5);
        assert_eq!(ring.entries.len(), 3);
        assert_eq!(ring.entries[0].seq, 3);
        assert_eq!(ring.since(3).len(), 2);
    }
}
