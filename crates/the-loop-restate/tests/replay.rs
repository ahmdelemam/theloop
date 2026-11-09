//! Crash-recovery tests against the real Restate server (phase-03 plan):
//!
//! - `replay_skips_llm`: kill the invocation mid-turn (after the last LLM
//!   result was journaled) → Restate replays from the journal → the mock LLM
//!   observes EXACTLY ONE request per turn.
//! - `sandbox_not_duplicated_on_replay`: kill right after the journaled
//!   sandbox create → replay returns the journaled handle → exactly one
//!   workspace, deterministic name, one `create` execution.
//!
//! Kill mechanism: a hook panics once inside the handler task, dropping the
//! in-flight invocation (Restate then retries it — the same replay path a
//! process restart takes).
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use the_loop_harness::PermissionPolicy;
use the_loop_types::TaskStatus;

/// Kill mid-turn: exactly one LLM request per turn across crash + replay.
#[tokio::test(flavor = "multi_thread")]
async fn replay_skips_llm() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("replay-llm");
    // Turn 0: tool call; turn 1: "done" (EndTurn → stop hook → kill).
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            tool_response("p1", "probe_read", serde_json::json!({"x": "a"})),
            text_response("done"),
        ],
        default_limits(),
        vec![Arc::new(ProbeTool::new("probe_read", true, 10))],
        vec![Arc::new(KillHook::new(false))],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "go", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done, "run must complete after replay");
    assert_eq!(s.final_answer.as_deref(), Some("done"));

    // Exactly one LLM request per turn — the journaled turn-0 and turn-1
    // results were returned on replay, NOT re-executed.
    let reqs = llm.requests();
    assert_eq!(
        reqs.len(),
        2,
        "no duplicate LLM calls after the crash: {reqs:?}"
    );
    // Turn 0's request has no prior assistant content; turn 1's request
    // carries turn 0's tool result (proving the history survived the crash).
    assert!(all_content(&reqs[0]).contains("go"));
    assert!(all_content(&reqs[1]).contains("probe_read saw a"));
    assert!(
        reqs[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| { !(m["role"] == "assistant" && m["tool_calls"].is_array()) }),
        "first request must be the fresh turn"
    );
}

/// Kill right after the sandbox create was journaled: replay reuses the
/// handle — one create execution, one workspace with the deterministic name.
#[tokio::test(flavor = "multi_thread")]
async fn sandbox_not_duplicated_on_replay() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("replay-sandbox");
    let (app, _llm, backend, tmp) = build_app(
        vec![text_response("instant")],
        default_limits(),
        vec![],
        vec![Arc::new(KillHook::new(true))],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "instant", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("instant"));

    // The journaled create returned the handle on replay: executed once.
    assert_eq!(
        backend.creates.load(Ordering::SeqCst),
        1,
        "sandbox create must not be duplicated on replay"
    );

    // Deterministic name persisted in the header.
    let sandbox = s.sandbox.expect("sandbox in header");
    assert_eq!(sandbox.name, session_id);
    assert_eq!(sandbox.session_id, session_id);

    // Exactly one workspace directory exists (the session workspace);
    // the replay did not create a second one. (The artifacts dir also holds
    // the artifact store's scratchpad, so count only `ws` entries.)
    let ws_root = tmp.path().join("artifacts").join("ws");
    assert!(
        ws_root.is_dir(),
        "workspace dir must exist after crash + replay"
    );
    let ws_count = std::fs::read_dir(tmp.path().join("artifacts"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.file_name() == "ws")
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        ws_count, 1,
        "exactly one workspace dir after crash + replay"
    );
}
