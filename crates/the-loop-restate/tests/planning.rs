//! Phase-05 planner/judge tests (plan §tests): plan validation, mode
//! routing, the deterministic-checks-first verification order, and the
//! judge guardrail — against the REAL running Restate server (compose, port
//! 8080) with in-process workers (threaded) and scripted mock LLMs
//! (phase-03 conventions, phase-05 plan test table).
//!
//! Requires the repo's Restate server: `docker compose up -d`.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use the_loop_harness::{AgentConfig, AgentDefinition, PermissionPolicy, QueryLoop};
use the_loop_types::{PlanRequest, TaskStatus, WorkspaceMode};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Agent definitions for the tests (mirrors `config/agents.yaml`).
fn test_agents() -> AgentConfig {
    let mut agents = BTreeMap::new();
    for (agent_type, workspace) in [
        ("explore", WorkspaceMode::SharedReadOnly),
        ("implement", WorkspaceMode::Shared),
    ] {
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
                report_max_tokens: 2000,
            },
        );
    }
    AgentConfig { agents }
}

/// A subagent [`QueryLoop`] for the orchestrated worker steps — mirrors the
/// `test_agents()` definitions (explore read-only, implement writes). Built
/// the same way as [`judge_loop`], so the Worker resolves it from the seeded
/// `subagent_loops` map instead of falling back to `from_config_for_subagent`
/// (which would read the real repo config and pick the wrong provider).
fn worker_loop(
    agent_type: &str,
    workspace: WorkspaceMode,
    allow: &[&str],
    deny: &[&str],
    max_turns: u32,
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
        2000,
        registry,
        context,
        agent,
        limits,
        workspace_mount.join("artifacts").join("ws"),
    )
}

/// The judge's read-only loop (hard rule 7): read_file/grep/glob_search/
/// git_diff only, `shared_read_only` workspace, 8 turns.
fn judge_loop(workspace_mount: std::path::PathBuf) -> QueryLoop {
    worker_loop(
        "judge",
        WorkspaceMode::SharedReadOnly,
        &["read_file", "grep", "glob_search", "git_diff"],
        &[
            "write_file",
            "edit_file",
            "shell",
            "write_todos",
            "load_skill",
            "spawn_subagent",
        ],
        8,
        workspace_mount,
    )
}

/// The two worker step loops (mirroring `test_agents()`): `explore` is
/// read-only, `implement` writes — the orchestrated plans dispatch steps to
/// these agent types.
fn worker_loops(workspace_mount: std::path::PathBuf) -> Vec<(String, QueryLoop)> {
    vec![
        (
            "explore".to_string(),
            worker_loop(
                "explore",
                WorkspaceMode::SharedReadOnly,
                &["read_file", "glob_search", "grep", "load_skill"],
                &["write_file", "edit_file", "shell", "spawn_subagent"],
                20,
                workspace_mount.clone(),
            ),
        ),
        (
            "implement".to_string(),
            worker_loop(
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
                workspace_mount,
            ),
        ),
    ]
}

/// A scripted planner response: a TaskPlan JSON (single `implement` step,
/// `checks` configurable).
fn plan_json(checks: &[&str]) -> serde_json::Value {
    let plan = serde_json::json!({
        "steps": [{
            "id": "s1",
            "description": "write the tests",
            "agent_type": "implement",
            "depends_on": [],
            "writes": true
        }],
        "success_criteria": ["unit tests pass"],
        "checks": checks
    });
    text_response(serde_json::to_string(&plan).unwrap().as_str())
}

/// Two-step plan (explore → implement, dependency chain).
fn two_step_plan_json(checks: &[&str]) -> serde_json::Value {
    let plan = serde_json::json!({
        "steps": [
            {
                "id": "s1",
                "description": "find the bug",
                "agent_type": "explore",
                "depends_on": [],
                "writes": false
            },
            {
                "id": "s2",
                "description": "fix the bug",
                "agent_type": "implement",
                "depends_on": ["s1"],
                "writes": true
            }
        ],
        "success_criteria": ["the bug is fixed", "tests pass"],
        "checks": checks
    });
    text_response(serde_json::to_string(&plan).unwrap().as_str())
}

fn judge_verdict(verdict: &str, extra: &str) -> serde_json::Value {
    text_response(&format!("{{\"verdict\":\"{verdict}\"{extra}}}"))
}

fn approve() -> serde_json::Value {
    judge_verdict("approve", ",\"summary\":\"everything checks out\"")
}

fn revise() -> serde_json::Value {
    judge_verdict(
        "revise",
        ",\"feedback\":\"the tests do not cover the fix\",\"focus_steps\":[\"s1\"]",
    )
}

/// The request whose system prompt is the JUDGE's (by marker).
fn judge_requests(llm: &MockLlm) -> Vec<serde_json::Value> {
    llm.requests()
        .into_iter()
        .filter(|req| system_of(req).contains("TEST CHILD PROMPT (judge)"))
        .collect()
}

/// The request whose system prompt is the PLANNER's (by seeded marker).
fn planner_requests(llm: &MockLlm) -> Vec<serde_json::Value> {
    llm.requests()
        .into_iter()
        .filter(|req| system_of(req).contains("TEST PLANNER PROMPT"))
        .collect()
}

/// Build the app for an orchestrated run: spawning enabled (agents seeded),
/// the judge loop seeded, the planner prompt seeded with a marker.
async fn orchestrated_app(
    script: Vec<serde_json::Value>,
) -> (
    Arc<the_loop_restate::AppState>,
    Arc<MockLlm>,
    tempfile::TempDir,
) {
    let tmp = tempfile::tempdir().unwrap();
    let judge = judge_loop(tmp.path().to_path_buf());
    let mut subagents = worker_loops(tmp.path().to_path_buf());
    subagents.push(("judge".to_string(), judge));
    let (app, llm, _backend, tmp) = build_spawning_app(
        script,
        default_limits(),
        vec![],
        vec![],
        Arc::new(PermissionPolicy::default()),
        10_000,
        4096,
        test_agents(),
        subagents,
    )
    .await;
    app.test_seed_prompt("planner", "TEST PLANNER PROMPT");
    (app, llm, tmp)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `plan_json_schema_valid` (phase-05 test table): the Planner service
/// returns a schema-valid TaskPlan for a well-formed scripted response —
/// and the LLM call used strict JSON-schema structured output.
#[tokio::test(flavor = "multi_thread")]
async fn plan_json_schema_valid() {
    let _gate = serialize_tests().await;
    let (app, llm, _tmp) = orchestrated_app(vec![plan_json(&["true"])]).await;
    let _worker = Worker::start_threaded(app).await;

    let resp = invoke_planner(&PlanRequest {
        goal: "add a test suite".into(),
        model: None,
        context: None,
    })
    .await;
    assert_eq!(resp.status().as_u16(), 200, "plan must succeed");
    let plan: the_loop_types::TaskPlan = resp.json().await.expect("TaskPlan json");
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].agent_type, "implement");
    assert_eq!(plan.checks, vec!["true"]);
    assert_eq!(plan.success_criteria, vec!["unit tests pass"]);

    // Strict structured output was requested (json_schema + strict: true).
    let req = &llm.requests()[0];
    assert_eq!(
        req["response_format"]["json_schema"]["strict"],
        serde_json::json!(true),
        "planner must request strict JSON schema: {req}"
    );
    // The planner prompt carried the allowed agent_types enum.
    assert!(
        system_of(req).contains("TEST PLANNER PROMPT"),
        "planner prompt marker missing"
    );
    assert!(system_of(req).contains("explore, implement"));
}

/// `plan_rejects_unknown_agent` (phase-05 test table, hard rule 8): a plan
/// naming an unknown agent_type is a terminal error.
#[tokio::test(flavor = "multi_thread")]
async fn plan_rejects_unknown_agent() {
    let _gate = serialize_tests().await;
    let ghost = serde_json::json!({
        "steps": [{
            "id": "s1",
            "description": "impossible",
            "agent_type": "ghost",
            "depends_on": [],
            "writes": false
        }],
        "success_criteria": ["nothing"],
        "checks": []
    });
    let (app, _llm, _tmp) = orchestrated_app(vec![text_response(
        serde_json::to_string(&ghost).unwrap().as_str(),
    )])
    .await;
    let _worker = Worker::start_threaded(app).await;

    let resp = invoke_planner(&PlanRequest {
        goal: "do something".into(),
        model: None,
        context: None,
    })
    .await;
    assert_eq!(
        resp.status().as_u16(),
        500,
        "unknown agent must be terminal"
    );
    let body = resp.text().await.unwrap_or_default();
    assert!(
        body.contains("unknown agent type `ghost`"),
        "error must name the unknown agent: {body}"
    );
}

/// `judge_approve_sets_done` (phase-05 test table): plan → worker → checks →
/// judge approve → status Done with the judge's summary as the final answer.
#[tokio::test(flavor = "multi_thread")]
async fn judge_approve_sets_done() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("plan-approve");
    let (app, llm, _tmp) = orchestrated_app(vec![
        plan_json(&["true"]),
        text_response("worker-done"),
        text_response("synthesis-done"),
        approve(),
    ])
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit_body(
        &session_id,
        serde_json::json!({"text": "add tests", "mode": "orchestrated"}),
        &unique_id("ik"),
    )
    .await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("everything checks out"));

    // The judge was called ONCE and graded EVIDENCE: its request carries the
    // worker report, the check result and the synthesis.
    let judge_reqs = judge_requests(&llm);
    assert_eq!(judge_reqs.len(), 1, "exactly one judge evaluation");
    let content = all_content(&judge_reqs[0]);
    assert!(content.contains("write the tests"), "plan visible to judge");
    assert!(content.contains("worker-done"), "worker report in evidence");
    assert!(content.contains("unit tests pass"), "rubric in evidence");
    assert!(content.contains("true"), "check command in evidence");
    assert!(content.contains("exit 0"), "check result in evidence");
    assert!(content.contains("synthesis-done"), "synthesis in evidence");
}

/// `orchestrated_end_to_end` (deliverable): two dependent steps run in plan
/// order (explore → implement) through the real Restate server; the judge's
/// evidence carries BOTH reports in order and the deterministic check output.
#[tokio::test(flavor = "multi_thread")]
async fn orchestrated_end_to_end() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("plan-e2e");
    let (app, llm, _tmp) = orchestrated_app(vec![
        two_step_plan_json(&["true"]),
        text_response("explore-found-bug"),
        text_response("implement-fixed-bug"),
        text_response("final-synthesis"),
        approve(),
    ])
    .await;
    let _worker = Worker::start_threaded(app).await;

    submit_body(
        &session_id,
        serde_json::json!({"text": "fix the bug", "mode": "orchestrated"}),
        &unique_id("ik"),
    )
    .await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);

    let judge_reqs = judge_requests(&llm);
    assert_eq!(judge_reqs.len(), 1);
    let content = all_content(&judge_reqs[0]);
    // Both worker reports, in execution (plan) order.
    let s1 = content.find("explore-found-bug").expect("step 1 report");
    let s2 = content.find("implement-fixed-bug").expect("step 2 report");
    assert!(s1 < s2, "reports must be ordered by the plan");
    assert!(content.contains("the bug is fixed"), "rubric in evidence");
    // Usage: the worker reports AND the synthesis are folded into the session
    // budget (each mock response = 3 in / 2 out). The planner and judge run
    // as separate services (their own roles/budgets), so they are NOT folded:
    // 2 workers + 1 synthesis = 3 session draws → 9 in / 6 out.
    assert_eq!(
        s.usage.input_tokens, 9,
        "usage folds worker + synthesis draws"
    );
    assert_eq!(s.usage.output_tokens, 6);
}

/// `judge_revise_loops_max_3` (phase-05 test table): three Revise verdicts
/// re-plan and re-execute; the FOURTH revise fails the run (guardrail).
#[tokio::test(flavor = "multi_thread")]
async fn judge_revise_loops_max_3() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("plan-revise");
    let mut script = Vec::new();
    for _ in 0..4 {
        script.push(plan_json(&["true"]));
        script.push(text_response("worker-done"));
        script.push(text_response("synthesis-done"));
        script.push(revise());
    }
    let (app, llm, _tmp) = orchestrated_app(script).await;
    let _worker = Worker::start_threaded(app).await;

    submit_body(
        &session_id,
        serde_json::json!({"text": "add tests", "mode": "orchestrated"}),
        &unique_id("ik"),
    )
    .await;
    let s = poll_done(&session_id, Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Failed);
    let err = s.error.as_deref().unwrap_or_default();
    assert!(
        err.contains("max judge iterations"),
        "error must name the guardrail: {err}"
    );
    // The judge was consulted exactly 4 times (3 revisions allowed, the 4th
    // revise trips the guardrail); the planner re-planned 4 times.
    assert_eq!(judge_requests(&llm).len(), 4);
    assert_eq!(planner_requests(&llm).len(), 4);
}

/// `failing_check_skips_judge` (phase-05 test table, verification order):
/// a failing deterministic check re-plans WITHOUT a judge LLM call; after
/// `max_judge_iterations` revisions the run fails.
#[tokio::test(flavor = "multi_thread")]
async fn failing_check_skips_judge() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("plan-check");
    // 4 attempts: 3 check-fail revisions + the final exhaustion.
    let mut script = Vec::new();
    for _ in 0..4 {
        script.push(plan_json(&["false"]));
        script.push(text_response("worker-done"));
        script.push(text_response("synthesis-done"));
    }
    let (app, llm, _tmp) = orchestrated_app(script).await;
    let _worker = Worker::start_threaded(app).await;

    submit_body(
        &session_id,
        serde_json::json!({"text": "add tests", "mode": "orchestrated"}),
        &unique_id("ik"),
    )
    .await;
    let s = poll_done(&session_id, Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Failed);
    let err = s.error.as_deref().unwrap_or_default();
    assert!(
        err.contains("Deterministic checks failed"),
        "error must name the failing checks: {err}"
    );
    // NEVER a judge call — a failing check revises without spending a
    // judge LLM turn (hard rule 5).
    assert_eq!(
        judge_requests(&llm).len(),
        0,
        "no judge call on failing checks"
    );
    assert_eq!(planner_requests(&llm).len(), 4, "4 re-plans");
}

/// `direct_mode_default` (phase-05 test table): a plain submit runs the
/// direct loop — NO Planner call at all.
#[tokio::test(flavor = "multi_thread")]
async fn direct_mode_default() {
    let _gate = serialize_tests().await;
    let session_id = unique_id("plan-direct");
    let (app, llm, _tmp) = orchestrated_app(vec![text_response("direct-done")]).await;
    let _worker = Worker::start_threaded(app).await;

    submit(&session_id, "just do the thing", &unique_id("ik")).await;
    let s = poll_done(&session_id, Duration::from_secs(90))
        .await
        .unwrap();
    assert_eq!(s.status, TaskStatus::Done);
    assert_eq!(s.final_answer.as_deref(), Some("direct-done"));

    // Exactly ONE LLM call — the main loop's. The Planner was never called.
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 1, "direct mode makes exactly one LLM call");
    assert!(system_of(&reqs[0]).contains("TEST SYSTEM PROMPT"));
    assert_eq!(planner_requests(&llm).len(), 0);
    assert_eq!(judge_requests(&llm).len(), 0);
}
