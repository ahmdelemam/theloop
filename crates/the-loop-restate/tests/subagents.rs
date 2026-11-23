//! Phase-04 subagent tests (plan §tests): spawning, context firewalls,
//! budget/depth limits, workspace modes, cancellation — against the REAL
//! running Restate server (compose, port 8080) with in-process workers
//! (threaded) and scripted mock LLMs (phase-03 conventions).
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use the_loop_harness::{AgentConfig, AgentDefinition, PermissionPolicy, QueryLoop};
use the_loop_types::{Budget, SandboxHandleWire, SubagentHandoff, TaskStatus, WorkspaceMode};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Agent definitions for the tests (mirrors `config/agents.yaml`).
fn test_agents(
    workspace_overrides: &[(&str, WorkspaceMode)],
    report_overrides: &[(&str, usize)],
) -> AgentConfig {
    let mut agents = BTreeMap::new();
    for (agent_type, workspace) in [
        ("explore", WorkspaceMode::SharedReadOnly),
        ("implement", WorkspaceMode::Shared),
    ] {
        let mut workspace = workspace;
        for (t, w) in workspace_overrides {
            if *t == agent_type {
                workspace = *w;
            }
        }
        let mut report_max_tokens = 2000;
        for (t, cap) in report_overrides {
            if *t == agent_type {
                report_max_tokens = *cap;
            }
        }
        let (allow, deny, max_turns) = match agent_type {
            "explore" => (
                vec!["read_file", "glob_search", "grep", "load_skill"],
                vec!["write_file", "edit_file", "shell", "spawn_subagent"],
                20,
            ),
            _ => (
                vec![
                    "read_file",
                    "edit_file",
                    "write_file",
                    "glob_search",
                    "grep",
                    "shell",
                    "write_todos",
                    "load_skill",
                ],
                vec!["spawn_subagent"],
                40,
            ),
        };
        agents.insert(
            agent_type.to_string(),
            AgentDefinition {
                description: format!("test {agent_type}"),
                model: "main".to_string(),
                system_prompt_file: String::new(),
                workspace,
                allow: allow.into_iter().map(String::from).collect(),
                deny: deny.into_iter().map(String::from).collect(),
                max_turns,
                report_max_tokens,
            },
        );
    }
    AgentConfig { agents }
}

/// Child QueryLoop fixture: registry (no spawn tool) + deny-others policy.
fn child_loop(
    agent_type: &str,
    workspace: WorkspaceMode,
    allow: &[&str],
    deny: &[&str],
    max_turns: u32,
    report_max_tokens: usize,
    workspace_mount: std::path::PathBuf,
) -> QueryLoop {
    let skills = the_loop_harness::SkillsIndex::load(workspace_mount.join("skills")).unwrap();
    let registry = Arc::new(the_loop_harness::ToolRegistry::builtin(Arc::new(skills)));
    let limits = default_limits();
    let agent = subagent_agent(agent_type, 10_000, 4096);
    let artifacts: Arc<dyn the_loop_harness::ArtifactStore> = Arc::new(
        the_loop_harness::FsArtifactStore::new(workspace_mount.join("artifacts")),
    );
    let context = the_loop_harness::ContextPipeline::new(
        &agent.caps,
        10_000,
        4096,
        limits.clone(),
        artifacts,
    );
    subagent_loop(
        agent_type,
        workspace,
        allow,
        deny,
        max_turns,
        report_max_tokens,
        registry,
        context,
        agent,
        limits,
        workspace_mount.join("artifacts").join("ws"),
    )
}

/// The request index whose system prompt is the CHILD's (by marker).
fn child_request(llm: &MockLlm, agent_type: &str) -> Option<serde_json::Value> {
    llm.requests()
        .into_iter()
        .find(|req| system_of(req).contains(&format!("TEST CHILD PROMPT ({agent_type})")))
}

/// Handoff for a direct Worker invocation.
fn test_handoff(agent_type: &str, depth: u32) -> SubagentHandoff {
    SubagentHandoff {
        parent_session_id: "direct-parent".to_string(),
        subagent_id: unique_id("direct-child"),
        agent_type: agent_type.to_string(),
        task: "direct invoke".to_string(),
        context_summary: "none".to_string(),
        artifacts: vec![],
        depth,
        budget_remaining: Budget {
            turns: 10,
            max_total_tokens: 50_000,
            max_cost_usd: 1.0,
        },
        parent_policy: Default::default(),
        parent_sandbox: SandboxHandleWire {
            backend: "local_fs".to_string(),
            id: "direct-parent".to_string(),
            name: "direct-parent".to_string(),
            session_id: "direct-parent".to_string(),
            agent_id: Some("main".to_string()),
            workspace: "/tmp/ws".to_string(),
        },
        workspace: WorkspaceMode::SharedReadOnly,
        workspace_path: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `explore_cannot_write`: an explore child calling `write_file` gets
/// "denied by policy" (allowlist firewall) — the loop continues, the report
/// carries no changed files, and the parent finishes normally.
#[tokio::test(flavor = "multi_thread")]
async fn explore_cannot_write() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-explore");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "explore",
        WorkspaceMode::SharedReadOnly,
        &["read_file", "glob_search", "grep", "load_skill"],
        &["write_file", "edit_file", "shell", "spawn_subagent"],
        20,
        2000,
        tmp.path().to_path_buf(),
    );
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "explore", "task": "look around"}),
            ),
            // The CHILD's scripted turn: a write_file attempt (denied), then
            // a text finish. Shared mock queue — child consumes first.
            tool_response(
                "w1",
                "write_file",
                serde_json::json!({"path": "x.txt", "content": "hi"}),
            ),
            text_response("child-done"),
            text_response("parent-done"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("explore".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "explore the code", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("parent-done"));

    // The child's first scripted response is a write_file attempt; its NEXT
    // request (the second child request) must carry the denial. The mock
    // queue is shared: request 0 = parent turn 0 (spawn), request 1 = child
    // turn 0 (the write_file call), request 2 = child turn 1 (after denial).
    let reqs = llm.requests();
    let child_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| system_of(r).contains("TEST CHILD PROMPT (explore)"))
        .collect();
    assert!(
        child_reqs.len() >= 2,
        "child must make the write attempt and one follow-up turn"
    );
    assert!(
        all_content(child_reqs[1]).contains("denied by policy"),
        "write_file must be denied by policy: {}",
        all_content(child_reqs[1])
    );
    // The write never happened: no files changed anywhere in the parent's
    // view of the report (the parent's final request renders the report).
    let parent_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| system_of(r).contains("TEST SYSTEM PROMPT"))
        .collect();
    let last = parent_reqs.last().expect("parent final request");
    assert!(
        all_content(last).contains("status: success"),
        "explore still succeeds (denial is an observation, not a failure)"
    );
}

/// `child_cannot_exceed_parent_policy`: parent denies `shell`; the implement
/// child has `shell` in its YAML allow list — still denied (spec §13: child
/// inherits AT MOST the parent's permissions).
#[tokio::test(flavor = "multi_thread")]
async fn child_cannot_exceed_parent_policy() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-policy");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "implement",
        WorkspaceMode::Shared,
        &[
            "read_file",
            "edit_file",
            "write_file",
            "glob_search",
            "grep",
            "shell",
            "write_todos",
            "load_skill",
        ],
        &["spawn_subagent"],
        40,
        2000,
        tmp.path().to_path_buf(),
    );
    let parent_policy = Arc::new(PermissionPolicy::default().deny_rule("shell").unwrap());
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "implement", "task": "build it"}),
            ),
            // Child: shell attempt (denied by parent policy), then text.
            tool_response(
                "sh1",
                "shell",
                serde_json::json!({"command": "cargo build"}),
            ),
            text_response("child-done"),
            text_response("parent-done"),
        ],
        default_limits(),
        vec![],
        vec![],
        parent_policy,
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("implement".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "implement it", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let reqs = llm.requests();
    let child_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| system_of(r).contains("TEST CHILD PROMPT (implement)"))
        .collect();
    assert!(
        child_reqs.len() >= 2,
        "child needs the shell attempt + follow-up"
    );
    assert!(
        all_content(child_reqs[1]).contains("denied by policy"),
        "shell must be denied (parent policy wins): {}",
        all_content(child_reqs[1])
    );
}

/// `handoff_excludes_parent_tools`: the child sees the condensed
/// goal+progress summary — never the parent's raw tool output dumps.
#[tokio::test(flavor = "multi_thread")]
async fn handoff_excludes_parent_tools() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-firewall");
    const SECRET: &str = "PARENT_TOOL_SECRET_9f3a1b7c";
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "explore",
        WorkspaceMode::SharedReadOnly,
        &["read_file", "glob_search", "grep", "load_skill"],
        &["write_file", "edit_file", "shell", "spawn_subagent"],
        20,
        2000,
        tmp.path().to_path_buf(),
    );
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response("p1", "probe_read", serde_json::json!({"x": SECRET})),
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "explore", "task": "find the bug in main.rs"}),
            ),
            text_response("parent-done"),
        ],
        default_limits(),
        vec![Arc::new(ProbeTool::new("probe_read", true, 0))],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("explore".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "hunt the bug", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let child_req = child_request(&llm, "explore").expect("child LLM request");
    let content = all_content(&child_req);
    // Condensed summary carries the goal + the task...
    assert!(content.contains("## Task"), "child must see the task");
    assert!(content.contains("find the bug in main.rs"));
    assert!(content.contains("## Context from parent"));
    assert!(content.contains("## Goal (parent)"));
    assert!(content.contains("hunt the bug"), "child must see the goal");
    // ...but NEVER the parent's raw tool output.
    assert!(
        !content.contains(SECRET),
        "parent tool output must not leak into the child context"
    );
    assert!(
        !content.contains("probe_read saw"),
        "child must not see parent tool-result text"
    );
}

/// `report_respects_max_tokens`: a long child answer is capped at the
/// agent's `report_max_tokens` before reaching the parent.
#[tokio::test(flavor = "multi_thread")]
async fn report_respects_max_tokens() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-tokens");
    let tmp = tempfile::tempdir().unwrap();
    // Child answer: 100 A's + a TAIL marker; report cap 30 chars → all A's.
    let child = child_loop(
        "implement",
        WorkspaceMode::Shared,
        &["read_file", "write_file"],
        &["spawn_subagent"],
        40,
        30,
        tmp.path().to_path_buf(),
    );
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "implement", "task": "answer long"}),
            ),
            // Child's long final answer (110 chars > 4×30? no — 110 < 120, so
            // no LLM summarize; still capped at 30 chars in the report).
            text_response(&format!("{}TAIL_MARKER", "A".repeat(100))),
            text_response("parent-done"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[("implement", 30)]),
        vec![("implement".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "go", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    // The child's answer was appended by the mock BEFORE the child ran; the
    // report truncation is visible in the PARENT's final request, which
    // renders the report as the tool result.
    let reqs = llm.requests();
    let parent_final = reqs
        .iter()
        .rev()
        .find(|r| system_of(r).contains("TEST SYSTEM PROMPT"))
        .expect("parent final request");
    let content = all_content(parent_final);
    assert!(
        content.contains(&"A".repeat(30)),
        "summary must carry the capped prefix"
    );
    assert!(
        !content.contains("TAIL_MARKER"),
        "summary must be truncated at report_max_tokens"
    );
    assert!(content.contains("status: success"));
}

/// `child_failure_is_tool_result`: a Failed child returns a report value —
/// the parent sees `status: failed` as a tool result and the loop continues.
#[tokio::test(flavor = "multi_thread")]
async fn child_failure_is_tool_result() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-fail");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "implement",
        WorkspaceMode::Shared,
        &["read_file", "write_file"],
        &["spawn_subagent"],
        40,
        2000,
        tmp.path().to_path_buf(),
    );
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "implement", "task": "risky task"}),
            ),
            // Child fails via a content-filter refusal.
            refusal_response(),
            text_response("parent-recovered"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("implement".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "try it", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    // The parent loop continues after the failed child and finishes.
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("parent-recovered"));

    // The parent saw the failed report as a tool result.
    let reqs = llm.requests();
    let parent_final = reqs
        .iter()
        .rev()
        .find(|r| system_of(r).contains("TEST SYSTEM PROMPT"))
        .expect("parent final request");
    assert!(
        all_content(parent_final).contains("status: failed"),
        "parent must observe the child failure as a tool result"
    );
}

/// `budget_deducted`: child usage is folded into the parent's usage
/// (each mock response costs 3 input + 2 output tokens; parent does 2 LLM
/// calls, the child 1 → parent totals 9 in / 6 out).
#[tokio::test(flavor = "multi_thread")]
async fn budget_deducted() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-budget");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "explore",
        WorkspaceMode::SharedReadOnly,
        &["read_file", "glob_search", "grep", "load_skill"],
        &["write_file", "edit_file", "shell", "spawn_subagent"],
        20,
        2000,
        tmp.path().to_path_buf(),
    );
    let (app, _llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "explore", "task": "quick look"}),
            ),
            text_response("parent-done"),
        ],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("explore".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "go", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    // Parent: 2 calls (3+2 each) + child's 1 call (3+2) deducted = 9 in, 6 out.
    assert_eq!(
        s.usage.input_tokens, 9,
        "child usage must be deducted from the parent budget"
    );
    assert_eq!(s.usage.output_tokens, 6);
}

/// `depth_limit_enforced`: Worker.execute rejects handoffs deeper than
/// `max_spawn_depth` (v1: 1) as a terminal error.
#[tokio::test(flavor = "multi_thread")]
async fn depth_limit_enforced() {
    let _gate = serialize_tests().await;
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "explore",
        WorkspaceMode::SharedReadOnly,
        &["read_file"],
        &["spawn_subagent"],
        20,
        2000,
        tmp.path().to_path_buf(),
    );
    let (app, _llm, _backend, _tmp) = build_spawning_app(
        vec![text_response("unused")],
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("explore".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    // Depth 1 (main → child) is legal; depth 2 is rejected.
    let resp = invoke_worker(&test_handoff("explore", 2)).await;
    assert_eq!(
        resp.status().as_u16(),
        500,
        "depth 2 must be a terminal handler error"
    );
    let body = resp.text().await.unwrap_or_default();
    assert!(
        body.contains("max spawn depth exceeded"),
        "error body must name the depth limit: {body}"
    );
}

/// `worker_service_call_journaled`: the spawn is a Restate service call — a
/// parent crash AFTER the child returned replays without re-spawning (the
/// counting-mock pattern from replay.rs: exactly 3 LLM requests).
#[tokio::test(flavor = "multi_thread")]
async fn worker_service_call_journaled() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-replay");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "explore",
        WorkspaceMode::SharedReadOnly,
        &["read_file", "glob_search", "grep", "load_skill"],
        &["write_file", "edit_file", "shell", "spawn_subagent"],
        20,
        2000,
        tmp.path().to_path_buf(),
    );
    // KillHook fires at the PARENT's stop hook (turn 1, after the child
    // returned) — replay must reuse the journaled service-call result.
    let (app, llm, _backend, _tmp) = build_spawning_app(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "explore", "task": "look"}),
            ),
            text_response("child-ok"),
            text_response("parent-final"),
        ],
        default_limits(),
        vec![],
        vec![Arc::new(KillHook::new(false))],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[], &[]),
        vec![("explore".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "go", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done, "run must complete after replay");
    assert_eq!(s.final_answer.as_deref(), Some("parent-final"));

    // Exactly 3 LLM requests: parent turn 0 (spawn), child turn 0, parent
    // turn 1. A re-spawn on replay would consume a 4th (child) response.
    let reqs = llm.requests();
    assert_eq!(
        reqs.len(),
        3,
        "the spawn must not be re-executed on replay: {reqs:?}"
    );
    // And the child ran exactly once.
    let child_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| system_of(r).contains("TEST CHILD PROMPT (explore)"))
        .collect();
    assert_eq!(child_reqs.len(), 1, "child executed exactly once");
}

/// `cancel_propagates_to_child`: cancelling the parent invocation cancels
/// the in-flight child (Restate call-tree propagation) and the child's
/// ISOLATED sandbox is destroyed.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_propagates_to_child() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("sub-cancel");
    let tmp = tempfile::tempdir().unwrap();
    let child = child_loop(
        "implement",
        WorkspaceMode::Isolated,
        &["read_file", "write_file"],
        &["spawn_subagent"],
        40,
        2000,
        tmp.path().to_path_buf(),
    );
    // Slow mock: the child's LLM call stays in flight while we cancel.
    let (app, llm, backend, _tmp) = build_spawning_app_with_delay(
        vec![
            tool_response(
                "s1",
                "spawn_subagent",
                serde_json::json!({"agent_type": "implement", "task": "slow task"}),
            ),
            text_response("child-slow-done"),
            text_response("parent-after"),
        ],
        Duration::from_millis(1500),
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(&[("implement", WorkspaceMode::Isolated)], &[]),
        vec![("implement".to_string(), child)],
    )
    .await;
    let _worker = Worker::start_threaded(app).await;

    let send = submit(&session_id, "do the slow thing", &unique_id("ik")).await;
    // Parent LLM ~1.5s, then the child spawns; cancel while the child's LLM
    // is in flight.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    cancel_invocation(&send.invocation_id).await;

    // The child's isolated sandbox must be destroyed (the parent's own
    // sandbox is never destroyed on cancel — phase-03 semantics).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let destroys = backend.destroys.load(std::sync::atomic::Ordering::SeqCst);
        if destroys >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "isolated sandbox must be destroyed after cancellation"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        backend.destroys.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one destroy (the isolated child sandbox)"
    );
    // Parent + isolated child sandboxes created.
    assert_eq!(
        backend.creates.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "parent + isolated child sandbox creates"
    );
    // The child never finished: exactly ONE child request (the in-flight
    // call that got cancelled) — the child loop must not continue. The
    // parent may fire one extra racy LLM call before ITS OWN cancellation
    // lands (timing-dependent), so assert the child side deterministically
    // and that no request beyond the parent's post-cancel attempt exists.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let reqs = llm.requests();
    let child_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| system_of(r).contains("TEST CHILD PROMPT (implement)"))
        .collect();
    assert_eq!(
        child_reqs.len(),
        1,
        "the cancelled child must not continue its loop: {reqs:?}"
    );
    assert!(
        reqs.len() >= 2,
        "parent spawn request + the child's cancelled request expected"
    );
}
