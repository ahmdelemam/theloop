//! Task budgets against the real Restate server: the budget is adopted on the
//! first submit, persists in the header, and stops the loop as `Incomplete`
//! (a usable wrap-up), never `Failed`.
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use the_loop_harness::{Limits, PermissionPolicy};
use the_loop_types::{TaskBudget, TaskStatus};

/// 24 tool turns available, a 3-turn budget → Incomplete after the ceiling,
/// and the budget is visible on `status`.
#[tokio::test(flavor = "multi_thread")]
async fn submit_budget_caps_the_run_and_persists() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("budget-turns");
    let script: Vec<serde_json::Value> = (0..24)
        .map(|i| {
            tool_response(
                &format!("t{i}"),
                "probe_read",
                serde_json::json!({"x": i.to_string()}),
            )
        })
        .chain(std::iter::once(text_response("wrap-up summary")))
        .collect();
    let (app, _llm, _backend, _tmp) = build_app(
        script,
        Limits {
            max_turns: 50,
            ..default_limits()
        },
        vec![Arc::new(ProbeTool::new("probe_read", true, 5))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app.clone()).await;

    submit_body(
        &session_id,
        serde_json::json!({ "text": "read forever", "budget": { "max_turns": 3 } }),
        &unique_id("ik"),
    )
    .await;

    let s = poll_done(&session_id, Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Incomplete);
    // 3 completed turns; the Incomplete settle bumps the turn for the final
    // checkpoint, so accept 3 or 4.
    assert!((3..=4).contains(&s.turn), "unexpected turn {}", s.turn);
    assert_eq!(
        s.budget,
        Some(TaskBudget {
            max_turns: Some(3),
            ..Default::default()
        }),
        "the budget must survive the checkpoint"
    );
    assert!(
        s.final_answer
            .unwrap_or_default()
            .contains("maximum turn count"),
        "the wrap-up must name the trigger"
    );
}

/// A zero budget can never be honoured: the submit is rejected instead of
/// silently running nothing.
#[tokio::test(flavor = "multi_thread")]
async fn zero_budget_is_refused() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("budget-zero");
    let (app, _llm, _backend, _tmp) = build_app(
        vec![text_response("never reached")],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app.clone()).await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let resp = client
        .post(format!("{INGRESS}/Session/{session_id}/submit/send"))
        .header("idempotency-key", unique_id("ik"))
        .json(&serde_json::json!({ "text": "never runs", "budget": { "max_turns": 0 } }))
        .send()
        .await
        .expect("POST submit/send");
    assert!(
        !resp.status().is_success(),
        "a zero budget must not be accepted: {}",
        resp.status()
    );
    let s = status(&session_id).await;
    assert_eq!(s.status, TaskStatus::Idle, "nothing may run");
}
