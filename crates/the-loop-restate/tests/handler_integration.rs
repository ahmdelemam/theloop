//! `handler_integration`: the Session Virtual Object against the REAL running
//! Restate server (compose, port 8080) — register an in-process worker,
//! submit with a canned mock LLM, poll `status` / `events`.
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use the_loop_harness::PermissionPolicy;
use the_loop_types::{AgentEvent, TaskStatus};

/// A canned conversation drives to Done; the `/send` response carries the
/// invocation id, `status` reports the durable outcome, and the sandbox was
/// created with a deterministic name (spec §8/§9.4).
#[tokio::test(flavor = "multi_thread")]
async fn submit_drives_canned_conversation_to_done() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("it-basic");
    let (app, llm, backend, _tmp) = build_app(
        vec![text_response("pong")],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    let send = submit(&session_id, "Reply with exactly: pong", &unique_id("ik")).await;
    assert!(
        !send.invocation_id.is_empty(),
        "send must return an invocation id"
    );

    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .expect("session must reach a terminal status");
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("pong"));
    assert!(s.turn >= 1);
    assert!(s.started_at.is_some());
    // Sandbox: created once, deterministic name (local_fs: session id).
    let sandbox = s.sandbox.expect("sandbox persisted in the header");
    assert_eq!(sandbox.name, session_id);
    assert_eq!(sandbox.backend, "local_fs");
    assert_eq!(backend.creates.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Destroyed on Done.
    assert_eq!(
        backend.destroys.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // The loop made exactly one LLM call.
    assert_eq!(llm.count(), 1);

    // Events ring carries the run.
    let evs = events(&session_id, 0).await;
    assert!(!evs.is_empty());
    assert!(
        evs.iter()
            .any(|e| matches!(e, AgentEvent::TurnStarted { .. }))
    );
    assert!(evs.iter().any(|e| matches!(
        e,
        AgentEvent::Finished {
            status: TaskStatus::Done
        }
    )));
    // events(since) honors the cursor (everything seen ⇒ empty).
    assert!(events(&session_id, evs.len() as u64).await.is_empty());
}

/// Two sends with the same idempotency key while the first is still running
/// return the SAME invocation id (safe CLI retries, spec §9.4).
#[tokio::test(flavor = "multi_thread")]
async fn idempotent_send_returns_same_invocation() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("it-idem");
    // Slow first response keeps the invocation in-flight for the second send.
    let llm =
        MockLlm::start_with_delay(vec![text_response("ok")], Duration::from_millis(1500)).await;
    let provider: Arc<dyn the_loop_llm::LlmProvider> =
        Arc::new(the_loop_llm::adapters::OpenAiCompatibleProvider::new_test(
            reqwest::Client::new(),
            format!("http://{}", llm.addr),
            "",
        ));
    let tmp = tempfile::tempdir().unwrap();
    let backend = Arc::new(CountingBackend::new(Arc::new(
        the_loop_sandbox::LocalFsSandboxBackend::new(tmp.path().join("artifacts")),
    )));
    let artifacts: Arc<dyn the_loop_harness::ArtifactStore> = Arc::new(
        the_loop_harness::FsArtifactStore::new(tmp.path().join("artifacts")),
    );
    let skills = the_loop_harness::SkillsIndex::load(tmp.path().join("skills")).unwrap();
    let registry = Arc::new(the_loop_harness::ToolRegistry::builtin(Arc::new(skills)));
    let agent = test_agent(10_000, 4096);
    let context = the_loop_harness::ContextPipeline::new(
        &agent.caps,
        10_000,
        4096,
        default_limits().clone(),
        artifacts.clone(),
    );
    let loop_ = the_loop_harness::QueryLoop::new(
        registry,
        Arc::new(PermissionPolicy::default()),
        Arc::new(the_loop_harness::HookRegistry::new()),
        context,
        agent,
        default_limits(),
        the_loop_harness::SandboxLaunchConfig {
            image: String::new(),
            network: the_loop_sandbox::SandboxNetwork::Isolated,
            workspace_mount: tmp.path().join("artifacts").join("ws"),
            memory_limit_mb: None,
            cpu_quota: None,
        },
    );
    let app = AppState::for_tests(loop_, provider, backend, default_limits(), artifacts);
    let _worker = Worker::start_threaded(app).await;

    let key = unique_id("idem-key");
    let first = submit(&session_id, "hello", &key).await;
    let second = submit(&session_id, "hello", &key).await;
    assert_eq!(
        first.invocation_id, second.invocation_id,
        "same idempotency key must deduplicate to one invocation"
    );
    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    // Deduplicated: the canned LLM was consumed exactly once.
    assert_eq!(llm.count(), 1);
}

/// The shared `status` handler answers while the exclusive `submit` is
/// running — progress polling never blocks the run (plan research spike).
#[tokio::test(flavor = "multi_thread")]
async fn status_visible_during_run() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("it-live");
    let script: Vec<serde_json::Value> = (0..15)
        .map(|i| {
            tool_response(
                &format!("t{i}"),
                "probe_read",
                serde_json::json!({"x": i.to_string()}),
            )
        })
        .chain(std::iter::once(text_response("finished")))
        .collect();
    let (app, _llm, _backend, _tmp) = build_app(
        script,
        default_limits(),
        vec![Arc::new(ProbeTool::new("probe_read", true, 5))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    let send = submit(&session_id, "keep going", &unique_id("ik")).await;
    assert!(!send.invocation_id.is_empty());

    // While the run is in-flight, status answers promptly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut observed_running = false;
    while tokio::time::Instant::now() < deadline {
        let s = status(&session_id).await;
        if s.status == TaskStatus::Running {
            observed_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(observed_running, "status must show Running mid-run");

    let s = poll_done(&session_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("finished"));
    assert_eq!(s.turn, 16);
}
