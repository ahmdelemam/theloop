//! Segmentation + follow-up tests against the real Restate server
//! (phase-03 plan, spec §9.2/§9.4):
//!
//! - `segment_yield_and_resume`: 25-turn mock run with turns_per_invocation=10
//!   → 3 handler invocations (submit + 2 one-way resumes), same result.
//! - `follow_up_preserves_history`: a second submit on the same session sees
//!   the first conversation and reuses the sandbox.
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use the_loop_harness::{Limits, PermissionPolicy};
use the_loop_types::TaskStatus;

/// 25 turns, turns_per_invocation=10 → exactly 3 invocations, one result.
#[tokio::test(flavor = "multi_thread")]
async fn segment_yield_and_resume() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("seg-25");
    let limits = Limits {
        max_turns: 50,
        turns_per_invocation: 10,
        ..default_limits()
    };
    let script: Vec<serde_json::Value> = (0..24)
        .map(|i| {
            tool_response(
                &format!("t{i}"),
                "probe_read",
                serde_json::json!({"x": i.to_string()}),
            )
        })
        .chain(std::iter::once(text_response("done after 25")))
        .collect();
    let (app, llm, _backend, _tmp) = build_app(
        script,
        limits,
        vec![Arc::new(ProbeTool::new("probe_read", true, 5))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app.clone()).await;

    submit(&session_id, "long run", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("done after 25"));
    assert_eq!(s.turn, 25, "all 25 turns completed across segments");

    // submit + 2 resumes = 3 distinct invocations (spec §9.2 segmentation),
    // replay-proof via distinct invocation ids.
    assert_eq!(
        app.invocations.lock().unwrap().len(),
        3,
        "25 turns at 10 turns/invocation must take 3 invocations"
    );
    // Every turn's LLM call happened exactly once.
    assert_eq!(llm.count(), 25);
    // The final request carried the full history (last tool result present).
    let reqs = llm.requests();
    assert!(all_content(reqs.last().unwrap()).contains("probe_read saw 23"));
}

/// A follow-up submit continues the conversation (second submit sees the
/// first) and reuses the session sandbox.
#[tokio::test(flavor = "multi_thread")]
async fn follow_up_preserves_history() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("followup");
    let (app, llm, backend, _tmp) = build_app(
        vec![
            text_response("ok, banana noted"),
            text_response("you said banana"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "remember the word banana", &unique_id("ik1")).await;
    let s1 = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s1.status, TaskStatus::Done);
    assert_eq!(s1.final_answer.as_deref(), Some("ok, banana noted"));

    submit(&session_id, "what did I tell you?", &unique_id("ik2")).await;
    // The status stays `Done` (previous run) until the follow-up checkpoints
    // its own result — wait for visible progress past run 1.
    let s2 = poll_until(
        &session_id,
        |s| s.is_terminal() && s.event_seq > s1.event_seq,
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(s2.status, TaskStatus::Done);
    assert_eq!(s2.final_answer.as_deref(), Some("you said banana"));
    assert!(s2.turn > s1.turn, "follow-up run must advance the turn");

    // The second submit's first request carried the whole first conversation.
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    let second_content = all_content(&reqs[1]);
    assert!(
        second_content.contains("remember the word banana"),
        "follow-up must see the first user message: {second_content}"
    );
    assert!(
        second_content.contains("ok, banana noted"),
        "follow-up must see the first assistant answer: {second_content}"
    );
    assert!(second_content.contains("what did I tell you?"));

    // The sandbox is re-created (get-or-create, same deterministic name)
    // for each run and destroyed when the run settles.
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
    assert_eq!(backend.destroys.load(Ordering::SeqCst), 2);
    assert_eq!(
        s2.sandbox.as_ref().map(|h| h.name.as_str()),
        Some(session_id.as_str())
    );
    assert_eq!(
        s2.sandbox.as_ref().map(|h| h.name.as_str()),
        s1.sandbox.as_ref().map(|h| h.name.as_str())
    );
}
