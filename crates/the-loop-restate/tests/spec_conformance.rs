//! `spec_conformance_on_restate`: the Phase 2 spec conformance suite
//! (agent-loop-spec §14) re-run through `RestateRuntime` on the real Restate
//! server. The in-memory assertions are re-implemented on the wire: the mock
//! LLM endpoint records every request body, and tool results / injected
//! messages are asserted from the NEXT request's message list.
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use the_loop_harness::{ArtifactStore as _, Limits, PermissionPolicy};
use the_loop_types::TaskStatus;

/// 1. Every tool use gets exactly one result — including deny, unknown-tool
/// and timeout paths (spec §14); results in original call order.
#[tokio::test(flavor = "multi_thread")]
async fn every_tool_use_gets_result() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-allresults");
    let (app, llm, _backend, tmp) = build_app(
        vec![
            tool_batch_response(vec![
                ("t1", "read_file", serde_json::json!({"path": "f.txt"})),
                ("t2", "shell", serde_json::json!({"command": "rm -rf /"})),
                ("t3", "no_such_tool", serde_json::json!({})),
                ("t4", "slow_tool", serde_json::json!({})),
            ]),
            text_response("all done"),
        ],
        default_limits(),
        vec![Arc::new(SlowTool::new())],
        vec![],
        Arc::new(PermissionPolicy::default().deny_rule("shell(rm*)").unwrap()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    // Put a file in place for the ok read.
    let workspace = tmp.path().join("artifacts").join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("f.txt"), b"hello").unwrap();

    submit(&session_id, "do the thing", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    // Second request carries the tool-results message with 4 results in
    // original order (t1..t4).
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2, "tool turn + final turn");
    let content = all_content(&reqs[1]);
    // Results come back in original call order (t1..t4).
    let positions: Vec<usize> = ["hello", "denied by policy", "unknown tool", "timed out"]
        .iter()
        .map(|needle| content.find(needle).unwrap_or(usize::MAX))
        .collect();
    assert!(
        positions.iter().all(|p| *p != usize::MAX)
            && positions[0] < positions[1]
            && positions[1] < positions[2]
            && positions[2] < positions[3],
        "results must come back in original call order: {content}"
    );
    assert!(
        content.contains("hello"),
        "ok read must return file content"
    );
    assert!(
        content.contains("denied by policy"),
        "denied shell must be an error result: {content}"
    );
    assert!(
        content.contains("unknown tool"),
        "unknown tool must be an error result: {content}"
    );
    assert!(
        content.contains("timed out"),
        "timeout must be an error result: {content}"
    );
}

/// 2. A denied tool is an observation — the loop continues (spec §14).
#[tokio::test(flavor = "multi_thread")]
async fn denied_tool_is_observation() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-deny");
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            tool_response("t1", "shell", serde_json::json!({"command": "rm -rf /"})),
            text_response("recovered by using another approach"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default().deny_rule("shell(rm*)").unwrap()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "do the thing", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(
        s.final_answer.as_deref(),
        Some("recovered by using another approach")
    );

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    assert!(all_content(&reqs[1]).contains("denied by policy"));
}

/// 3. Schema errors go back as observations; the next turn repairs (§14).
#[tokio::test(flavor = "multi_thread")]
async fn invalid_args_repair() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-repair");
    let (app, llm, _backend, tmp) = build_app(
        vec![
            tool_response("t1", "read_file", serde_json::json!({"offset": 1})),
            tool_response("t2", "read_file", serde_json::json!({"path": "f.txt"})),
            text_response("repaired"),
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
    let workspace = tmp.path().join("artifacts").join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("f.txt"), b"content here").unwrap();

    submit(&session_id, "read the file", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("repaired"));

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    let r1 = all_content(&reqs[1]);
    assert!(
        r1.contains("path"),
        "schema violation must name the missing field: {r1}"
    );
    let r2 = all_content(&reqs[2]);
    assert!(
        r2.contains("content here"),
        "repaired read must succeed: {r2}"
    );
}

/// 4. Consecutive read-only calls overlap in time; results in call order (§14).
#[tokio::test(flavor = "multi_thread")]
async fn parallel_read_only_batch() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-parallel");
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            tool_batch_response(vec![
                ("p1", "probe_read", serde_json::json!({"x": "a"})),
                ("p2", "probe_read", serde_json::json!({"x": "b"})),
            ]),
            text_response("done"),
        ],
        default_limits(),
        vec![Arc::new(ProbeTool::new("probe_read", true, 250))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    let t0 = std::time::Instant::now();
    submit(&session_id, "probe", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(s.status, TaskStatus::Done);

    // Two 250ms sleeps overlapped → well under 500ms of tool time (the
    // submit includes HTTP + Restate overhead, so the bound is generous).
    assert!(
        elapsed < Duration::from_millis(900),
        "read-only batch should overlap (elapsed {elapsed:?})"
    );

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    let content = all_content(&reqs[1]);
    let p1 = content.find("probe_read saw a").unwrap_or(usize::MAX);
    let p2 = content.find("probe_read saw b").unwrap_or(usize::MAX);
    assert!(
        p1 != usize::MAX && p2 != usize::MAX && p1 < p2,
        "results must come back in original call order: {content}"
    );
}

/// 5. Writes and shell are sequential — never overlap (spec §14).
#[tokio::test(flavor = "multi_thread")]
async fn writes_are_sequential() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-sequential");
    let (app, _llm, _backend, _tmp) = build_app(
        vec![
            tool_batch_response(vec![
                ("w1", "probe_write", serde_json::json!({"x": "1"})),
                ("w2", "probe_write", serde_json::json!({"x": "2"})),
            ]),
            text_response("done"),
        ],
        default_limits(),
        vec![Arc::new(ProbeTool::new("probe_write", false, 200))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    let t0 = std::time::Instant::now();
    submit(&session_id, "write", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(s.status, TaskStatus::Done);
    assert!(
        elapsed >= Duration::from_millis(380),
        "writes must run sequentially (elapsed {elapsed:?})"
    );
}

/// 6. MaxTokens on plain text → "continue exactly where you stopped" (§14).
#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_text_continues() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-texttrunc");
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            truncated_text("partial answer trunca"),
            text_response("finished answer"),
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

    submit(&session_id, "write a long answer", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert!(
        s.final_answer
            .as_deref()
            .unwrap()
            .contains("finished answer")
    );

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    let second = all_content(&reqs[1]);
    assert!(
        second.contains("continue exactly where you stopped"),
        "{second}"
    );
    assert!(second.contains("partial answer trunca"));
}

/// 7. MaxTokens mid tool call → error result + one retry with doubled
/// max_output_tokens (§14).
#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_tool_retry() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-tooltrunc");
    let (app, llm, _backend, tmp) = build_app(
        vec![
            truncated_tool("t1", "read_file", serde_json::json!({"path": "f.txt"})),
            tool_response("t2", "read_file", serde_json::json!({"path": "f.txt"})),
            text_response("retried fine"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        8192,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;
    let workspace = tmp.path().join("artifacts").join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("f.txt"), b"data").unwrap();

    submit(&session_id, "read", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0]["max_tokens"], 4096);
    assert_eq!(
        reqs[1]["max_tokens"], 8192,
        "retry must double max_output_tokens"
    );
    assert!(all_content(&reqs[1]).contains("truncated"));
}

/// 8. max_turns → one tool-less wrap-up call, status Incomplete (§14).
#[tokio::test(flavor = "multi_thread")]
async fn max_turns_wraps_up() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-wrap");
    let limits = Limits {
        max_turns: 1,
        ..default_limits()
    };
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            tool_response(
                "t1",
                "write_todos",
                serde_json::json!({"todos": [{"text": "task", "status": "pending"}]}),
            ),
            text_response("summary: half done, next is X"),
        ],
        limits,
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "do stuff", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Incomplete);
    assert!(s.final_answer.as_deref().unwrap().contains("half done"));

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    // The wrap-up call has no tools and asks for a status summary.
    assert!(
        reqs[1]
            .get("tools")
            .and_then(|t| t.as_array())
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(reqs[1]["tool_choice"], "none");
    assert!(all_content(&reqs[1]).contains("status summary"));
}

/// 9. Doom loop: warning injected at 3 repeats, wrap-up at 5 (§14).
#[tokio::test(flavor = "multi_thread")]
async fn doom_loop_detected() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-doom");
    let limits = Limits {
        doom_loop_warn: 3,
        doom_loop_stop: 5,
        ..default_limits()
    };
    let script: Vec<serde_json::Value> = (0..5)
        .map(|_| tool_response("t", "read_file", serde_json::json!({"path": "f.txt"})))
        .chain(std::iter::once(text_response("doom summary")))
        .collect();
    let (app, llm, _backend, tmp) = build_app(
        script,
        limits,
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;
    let workspace = tmp.path().join("artifacts").join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("f.txt"), b"same file").unwrap();

    submit(&session_id, "loop", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Incomplete);
    assert!(s.final_answer.as_deref().unwrap().contains("doom summary"));

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 6, "5 tool turns + 1 wrap-up call");
    // Warning injected after the 3rd repeat → visible in request 4.
    assert!(
        all_content(&reqs[3]).contains("Change your approach"),
        "expected a doom-loop warning in the 4th request"
    );
}

/// 10. Serialized tools + system are byte-identical across turns (§14).
#[tokio::test(flavor = "multi_thread")]
async fn prefix_stable_across_turns() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-prefix");
    let (app, llm, _backend, tmp) = build_app(
        vec![
            tool_response("t1", "read_file", serde_json::json!({"path": "f.txt"})),
            tool_response(
                "t2",
                "write_todos",
                serde_json::json!({"todos": [{"text": "x", "status": "pending"}]}),
            ),
            text_response("final"),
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
    let workspace = tmp.path().join("artifacts").join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("f.txt"), b"data").unwrap();

    submit(&session_id, "stable", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    for pair in [(&reqs[0], &reqs[1]), (&reqs[1], &reqs[2])] {
        assert_eq!(
            system_of(pair.0),
            system_of(pair.1),
            "system must be byte-stable"
        );
        assert_eq!(
            serde_json::to_string(&pair.0["tools"]).unwrap(),
            serde_json::to_string(&pair.1["tools"]).unwrap(),
            "tool list must be byte-stable"
        );
    }
    assert!(!system_of(&reqs[0]).contains("system-reminder"));
    assert!(all_content(&reqs[0]).contains("system-reminder"));
}

/// 11. Large outputs spill to artifacts with a one-line pointer (§14/§5.4).
#[tokio::test(flavor = "multi_thread")]
async fn spill_large_output() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-spill");
    let (app, llm, _backend, tmp) = build_app(
        vec![
            tool_response("big1", "big_output", serde_json::json!({})),
            text_response("done"),
        ],
        default_limits(),
        vec![Arc::new(BigOutputTool::new(50_000))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "big", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    let content = all_content(&reqs[1]);
    assert!(content.contains("[truncated:"), "{content}");
    assert!(content.contains("tool-outputs/big1.txt"), "{content}");

    // The full output lives in the artifact store.
    let artifacts = the_loop_harness::FsArtifactStore::new(tmp.path().join("artifacts"));
    let full = artifacts
        .read_tool_output(&session_id, "tool-outputs/big1.txt")
        .unwrap()
        .expect("artifact must exist");
    assert_eq!(full.len(), 50_000);
}

/// 12. Stop hook forces continuation, capped at max_stop_hook_retries (§14).
#[tokio::test(flavor = "multi_thread")]
async fn stop_hook_forces_continue() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("conf-stophook");
    let limits = Limits {
        max_stop_hook_retries: 2,
        ..default_limits()
    };
    let (app, llm, _backend, _tmp) = build_app(
        vec![
            text_response("done 1"),
            text_response("done 2"),
            text_response("done 3"),
        ],
        limits,
        vec![],
        vec![Arc::new(NeverStop)],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "finish", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3, "two injections then the cap forces Done");
    assert!(all_content(&reqs[1]).contains("tests are failing"));
    assert!(all_content(&reqs[2]).contains("tests are failing"));
}
