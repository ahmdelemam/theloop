//! State-layout unit tests (phase-03 plan test table): serde round-trips and
//! the journal-size discipline — no Restate server needed.

use std::collections::BTreeMap;
use std::sync::Mutex;

use chrono::Utc;
use serde::Serialize;
use serde::de::DeserializeOwned;
use the_loop_harness::LoopState;
use the_loop_restate::{StateKv, checkpoint_state, load_state};
use the_loop_types::{
    AgentEvent, EventRing, LoopStateHeader, Message, SandboxHandleWire, TaskStatus, UserMessage,
};

/// In-memory K/V recording write counts per key.
struct MockKv {
    values: Mutex<BTreeMap<String, serde_json::Value>>,
    write_counts: Mutex<BTreeMap<String, u32>>,
}

impl MockKv {
    fn new() -> Self {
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
        match self.values.lock().unwrap().get(key).cloned() {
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

fn state(turn: u32, session: &str) -> LoopState {
    let mut st = LoopState::new(session, "main", Utc::now());
    st.turn = turn;
    st.status = TaskStatus::Running;
    st
}

fn load(kv: &MockKv, session: &str) -> (LoopState, LoopStateHeader) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async { load_state(kv, session, "main", Utc::now()).await.unwrap() })
}

/// `loop_state_serde`: header / ring / user-message round-trips through the
/// durable K/V layout.
#[test]
fn loop_state_serde() {
    let kv = MockKv::new();
    let mut watermark = 0usize;
    let mut ring = EventRing::default();

    // Turn 1: user goal + assistant answer + a sandbox handle + events.
    let mut st = state(1, "sess-serde");
    st.messages.push(Message::user("hello"));
    st.messages.push(Message::assistant(vec![
        the_loop_types::ContentBlock::text("hi"),
    ]));
    st.status = TaskStatus::Done;
    st.final_answer = Some("hi".into());
    st.model_alias = Some("fast".into());
    st.todos = vec![the_loop_harness::TodoItem {
        text: "ship".into(),
        status: "pending".into(),
    }];
    checkpoint_state(
        &kv,
        &st,
        &mut watermark,
        vec![AgentEvent::Finished {
            status: TaskStatus::Done,
        }],
        &mut ring,
        Some(SandboxHandleWire {
            backend: "local_fs".into(),
            id: "sess-serde".into(),
            name: "sess-serde".into(),
            session_id: "sess-serde".into(),
            agent_id: Some("main".into()),
            workspace: "/tmp/ws".into(),
        }),
        0.25,
    );

    // Header round-trip.
    let (loaded, header) = load(&kv, "sess-serde");
    assert_eq!(header.status, TaskStatus::Done);
    assert_eq!(header.turn, 1);
    assert_eq!(header.final_answer.as_deref(), Some("hi"));
    assert_eq!(header.model_alias.as_deref(), Some("fast"));
    assert_eq!(header.cost_usd, 0.25);
    assert_eq!(header.agent_id.as_deref(), Some("main"));
    assert_eq!(header.sandbox.as_ref().unwrap().name, "sess-serde");
    assert_eq!(header.todos.len(), 1);
    assert_eq!(header.event_seq, 1);

    // Messages + todos + final answer restore.
    assert_eq!(loaded.messages.len(), 2);
    assert_eq!(loaded.messages[0].text(), Some("hello"));
    assert_eq!(loaded.messages[1].text(), Some("hi"));
    assert_eq!(loaded.todos[0].text, "ship");
    assert_eq!(loaded.final_answer.as_deref(), Some("hi"));
    assert_eq!(loaded.status, TaskStatus::Done);

    // Events ring persisted.
    let ring_loaded: EventRing = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async { kv.get_state("events").await.unwrap().unwrap() });
    assert_eq!(ring_loaded.next_seq, 1);
    assert_eq!(ring_loaded.since(0).len(), 1);

    // UserMessage serde (CLI body shape).
    let msg: UserMessage = serde_json::from_str(r#"{"text": "hi"}"#).unwrap();
    assert_eq!(msg.text, "hi");
    assert!(msg.agent.is_none());
}

/// `journal_size_bounded`: per-turn journal growth is independent of the turn
/// number — each turn writes ONE new `msg:{turn}` key (never rewritten),
/// a constant-size payload, and a small header (spec §8).
#[test]
fn journal_size_bounded() {
    let kv = MockKv::new();
    let mut watermark = 0usize;
    let mut ring = EventRing::default();
    let turn_payload = vec![
        Message::assistant(vec![the_loop_types::ContentBlock::text("constant")]),
        Message::tool_results(vec![the_loop_types::ContentBlock::tool_result(
            "t1", "ok", false,
        )]),
    ];

    let mut st = state(1, "sess-journal");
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
    for turn in 1..=40u32 {
        assert_eq!(
            counts.get(&format!("msg:{turn:06}")).copied().unwrap_or(0),
            1,
            "msg key for turn {turn} must be written exactly once"
        );
    }
    // The header is never rewritten with history embedded: it stays small.
    let header_len = {
        let values = kv.values.lock().unwrap();
        values["loop_state"].to_string().len()
    };
    assert!(header_len < 1024, "header must be small, got {header_len}");

    // Per-turn payload size is constant across turns (the first key also
    // carries the initial user goal, so compare from turn 2 onward).
    {
        let values = kv.values.lock().unwrap();
        let second = values["msg:000002"].to_string().len();
        let last = values["msg:000040"].to_string().len();
        assert_eq!(second, last);

        // Total K/V size grows ~linearly: per-turn payload × turns + constants.
        let total: usize = values.values().map(|v| v.to_string().len()).sum();
        assert!(
            total < (second + 128) * 41,
            "state must grow ~linearly with turns (no quadratic history rewrite): {total}"
        );
    }

    // The loaded tail is the full conversation.
    let (loaded, header) = load(&kv, "sess-journal");
    assert_eq!(header.turn, 40);
    assert_eq!(loaded.messages.len(), 1 + 40 * 2);
}
