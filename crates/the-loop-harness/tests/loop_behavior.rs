//! Phase-02 plan test table (phase-02-harness-core.md §Tests) plus the
//! system-prompt stability and skills tests.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use the_loop_harness::{
    AgentRuntime, ApprovalResolver, Hook, HookRegistry, InMemoryRuntime, Limits, PermissionPolicy,
    PreToolDecision, RunOutcome, SkillsIndex, ToolRegistry,
};
use the_loop_types::{ContentBlock, Message, ModelResponse, Role, StopReason, TaskBudget, Usage};

fn limits() -> Limits {
    Limits {
        max_turns: 50,
        max_stop_hook_retries: 3,
        ..Default::default()
    }
}

fn usage_response(response: ModelResponse, input_tokens: u64) -> ModelResponse {
    let mut r = response;
    r.usage = Usage {
        input_tokens,
        ..r.usage
    };
    r
}

/// Plan table: single-turn text answer.
#[tokio::test]
async fn query_loop_single_turn_answer() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![text_response("hello world")],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-single");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Done(answer) = outcome else {
        panic!("expected Done, got {outcome:?}");
    };
    assert_eq!(answer.text, "hello world");
    assert_eq!(answer.turns, 1);
    assert_eq!(llm.requests().len(), 1);
    let req = &llm.requests()[0];
    assert_eq!(req.system, "TEST SYSTEM PROMPT");
    // The user goal is present and the sandbox got no tool call.
    assert_eq!(
        st.messages.iter().filter(|m| m.role == Role::Tool).count(),
        0
    );
    // Events: turn started + assistant message + finished.
    let events = h.runtime.events();
    assert!(events.iter().any(|e| matches!(
        e,
        the_loop_types::AgentEvent::Finished {
            status: the_loop_types::TaskStatus::Done
        }
    )));
}

/// Plan table: model calls read_file, result feeds back, then it finishes.
#[tokio::test]
async fn query_loop_tool_round_trip() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response("t1", "read_file", serde_json::json!({"path": "a.txt"})),
            text_response("saw it"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-roundtrip");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "a.txt", b"the file body")
        .await
        .unwrap();

    let outcome = drive(&h, &mut st).await;
    let RunOutcome::Done(answer) = outcome else {
        panic!("expected Done, got {outcome:?}");
    };
    assert_eq!(answer.text, "saw it");
    // The second request contained the tool result with the file body.
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    let ser = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(ser.contains("the file body"), "{ser}");
}

/// Plan table: a denied shell is an is_error observation; the loop continues.
#[tokio::test]
async fn permission_denied_is_observation() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response(
                "t1",
                "shell",
                serde_json::json!({"command": "git push --force"}),
            ),
            text_response("switched to a safe approach"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    h.loop_.permissions = Arc::new(
        PermissionPolicy::default()
            .deny_rule("shell(git push*)")
            .unwrap(),
    );
    let mut st = session(&h, "sess-perm-deny");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Done(answer) = outcome else {
        panic!("expected Done (loop continued), got {outcome:?}");
    };
    assert!(answer.text.contains("safe approach"));
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert!(results[0].2 && results[0].1.contains("denied by policy"));
}

/// Plan table: non-unique old_string without replace_all → actionable error.
#[tokio::test]
async fn edit_file_unique_match() {
    let llm = Arc::new(RecordingMockLlm::new("mock-a", vec![text_response("x")]));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-edit");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&st, h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "dup.txt", b"aaa bbb aaa")
        .await
        .unwrap();

    // First: read it (ledger entry), then edit.
    let read = h.loop_.registry.get("read_file").unwrap();
    read.execute(&ctx, serde_json::json!({"path": "dup.txt"}))
        .await
        .unwrap();

    let edit = h.loop_.registry.get("edit_file").unwrap();
    // Non-unique old_string → error with counts.
    let err = edit
        .execute(
            &ctx,
            serde_json::json!({"path": "dup.txt", "old_string": "aaa", "new_string": "zzz"}),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("matches 2 times"), "{err}");
    // Unique match succeeds.
    let out = edit
        .execute(
            &ctx,
            serde_json::json!({"path": "dup.txt", "old_string": "bbb", "new_string": "yyy"}),
        )
        .await
        .unwrap();
    assert!(out.text.contains("replaced 1 occurrence"));
    let now = h.backend.read_file(&ctx.sandbox, "dup.txt").await.unwrap();
    assert_eq!(String::from_utf8_lossy(&now), "aaa yyy aaa");
}

/// Plan table: stale read — editing after the file changed on disk is
/// rejected with an actionable message.
#[tokio::test]
async fn edit_file_stale_read() {
    let llm = Arc::new(RecordingMockLlm::new("mock-a", vec![text_response("x")]));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-stale");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&st, h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"version 1")
        .await
        .unwrap();

    let read = h.loop_.registry.get("read_file").unwrap();
    read.execute(&ctx, serde_json::json!({"path": "f.txt"}))
        .await
        .unwrap();

    // Unedited → edit works.
    let edit = h.loop_.registry.get("edit_file").unwrap();
    edit.execute(
        &ctx,
        serde_json::json!({"path": "f.txt", "old_string": "version 1", "new_string": "version 2"}),
    )
    .await
    .unwrap();

    // The model's ledger still says "version 2"; the file changed externally.
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"changed elsewhere")
        .await
        .unwrap();
    let err = edit
        .execute(
            &ctx,
            serde_json::json!({"path": "f.txt", "old_string": "version 2", "new_string": "version 3"}),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("changed on disk"), "{err}");
    assert!(err.to_string().contains("Re-read"), "{err}");

    // Never-read file → also rejected.
    h.backend
        .write_file(&ctx.sandbox, "g.txt", b"x")
        .await
        .unwrap();
    let err = edit
        .execute(
            &ctx,
            serde_json::json!({"path": "g.txt", "old_string": "x", "new_string": "y"}),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not been read"), "{err}");
}

/// Plan table: old tool outputs replaced by stubs in batches; the spilled
/// artifact keeps the full text.
#[tokio::test]
async fn tool_result_clearing() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            usage_response(
                tool_response("t1", "read_file", serde_json::json!({"path": "f.txt"})),
                500,
            ),
            usage_response(
                tool_response("t2", "read_file", serde_json::json!({"path": "f.txt"})),
                500,
            ),
            usage_response(
                tool_response("t3", "read_file", serde_json::json!({"path": "f.txt"})),
                500,
            ),
            text_response("done"),
        ],
    ));
    // Window 1000, reserve 100 → 900 usable; threshold 540. With 500 input
    // tokens per call, clearing triggers at turn 2 (keep last 1 turn).
    let mut h = build_harness(llm.clone(), limits(), 1000, 100);
    h.loop_.context = h.loop_.context.with_clear_after_turns(1);
    let mut st = session(&h, "sess-clearing");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"42 matches in src/")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");

    // The turn-0 tool result became a stub in history.
    let stubbed = st
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .any(|p| match p {
            the_loop_types::ToolResultPart::Text { text } => text.contains("[cleared: read_file"),
            _ => false,
        });
    assert!(stubbed, "old tool result should be stubbed");

    // The final request the model saw contains the stub, pointing at the artifact.
    let reqs = llm.requests();
    let last_ser = serde_json::to_string(&reqs.last().unwrap().messages).unwrap();
    assert!(last_ser.contains("[cleared: read_file"), "{last_ser}");
    assert!(last_ser.contains("tool-outputs/t1.txt"), "{last_ser}");
    // The full text is recoverable from the artifact.
    let full = h
        .artifacts
        .read_tool_output("sess-clearing", "tool-outputs/t1.txt")
        .unwrap()
        .unwrap();
    // The artifact keeps the full (line-numbered) tool result.
    assert!(full.contains("42 matches in src/"), "{full}");
}

/// Plan table: system prompt assembled once, byte-stable across turns.
#[tokio::test]
async fn system_prompt_stable() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response(
                "t1",
                "write_todos",
                serde_json::json!({"todos": [{"text": "a", "status": "pending"}]}),
            ),
            tool_response(
                "t2",
                "write_todos",
                serde_json::json!({"todos": [{"text": "b", "status": "done"}]}),
            ),
            text_response("done"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-stable");
    start(&h, &mut st).await;
    let frozen = st.system_prompt.clone();
    assert_eq!(frozen, "TEST SYSTEM PROMPT");
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    let sys0 = &reqs[0].system;
    assert_eq!(sys0, &reqs[1].system);
    assert_eq!(sys0, &reqs[2].system);
    // The state keeps the same frozen prompt too.
    assert_eq!(st.system_prompt, frozen);
    // Per-turn data (todos, budget) lives on the tail, not the system prompt.
    assert!(!sys0.contains("todos:"));
    assert!(!sys0.contains("budget left"));
}

/// Plan table: pre_tool_use Modify rewrites input; Block becomes an error
/// result; session_start fires.
#[tokio::test]
async fn hook_pre_modify_and_block() {
    struct ModifyProbeRead;
    #[async_trait::async_trait]
    impl Hook for ModifyProbeRead {
        async fn pre_tool_use(
            &self,
            call: &the_loop_harness::ToolUse,
        ) -> Result<PreToolDecision, the_loop_harness::HarnessError> {
            if call.name == "probe_read" {
                Ok(PreToolDecision::Modify(
                    serde_json::json!({"x": "modified-value"}),
                ))
            } else {
                Ok(PreToolDecision::Continue)
            }
        }
    }
    struct BlockProbeWrite;
    #[async_trait::async_trait]
    impl Hook for BlockProbeWrite {
        async fn pre_tool_use(
            &self,
            call: &the_loop_harness::ToolUse,
        ) -> Result<PreToolDecision, the_loop_harness::HarnessError> {
            if call.name == "probe_write" {
                Ok(PreToolDecision::Block("no writes in this run".into()))
            } else {
                Ok(PreToolDecision::Continue)
            }
        }
    }
    struct SessionFlag {
        flag: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl Hook for SessionFlag {
        async fn session_start(
            &self,
            _st: &the_loop_harness::LoopState,
        ) -> Result<(), the_loop_harness::HarnessError> {
            self.flag.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            Message::assistant(vec![
                ContentBlock::tool_use("p1", "probe_read", serde_json::json!({"x": "orig"})),
                ContentBlock::tool_use("p2", "probe_write", serde_json::json!({"x": "1"})),
            ])
            .pipe(|m| ModelResponse {
                message: m,
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            }),
            text_response("done"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut registry = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    registry.register(Arc::new(ProbeTool::new("probe_read", true, 10)));
    registry.register(Arc::new(ProbeTool::new("probe_write", false, 10)));
    h.loop_.registry = Arc::new(registry);
    let flag = Arc::new(AtomicBool::new(false));
    let mut hooks = HookRegistry::new();
    hooks.push(Arc::new(ModifyProbeRead));
    hooks.push(Arc::new(BlockProbeWrite));
    hooks.push(Arc::new(SessionFlag { flag: flag.clone() }));
    h.loop_.hooks = Arc::new(hooks);

    let mut st = session(&h, "sess-hooks");
    start(&h, &mut st).await;
    assert!(flag.load(Ordering::SeqCst), "session_start hook must fire");
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert_eq!(results.len(), 2);
    // Modify rewrote the input.
    assert!(
        results[0].1.contains("saw modified-value"),
        "{}",
        results[0].1
    );
    // Block became an error result.
    assert!(results[1].2 && results[1].1.contains("blocked by hook"));
}

/// Plan table: SKILL.md frontmatter indexed; load_skill returns the body.
#[tokio::test]
async fn skills_index_and_load() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_dir = tmp.path().join("pytest");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: pytest\ndescription: write pytest suites\n---\n# Pytest\n\nUse parametrize.\n",
    )
    .unwrap();
    let index = Arc::new(SkillsIndex::load(tmp.path()).unwrap());

    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response("s1", "load_skill", serde_json::json!({"name": "pytest"})),
            text_response("skill loaded"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let registry = ToolRegistry::builtin(index);
    h.loop_.registry = Arc::new(registry);
    let mut st = session(&h, "sess-skills");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert!(!results[0].2);
    assert!(results[0].1.contains("Use parametrize"), "{}", results[0].1);
    // Frontmatter is stripped from the body.
    assert!(
        !results[0].1.contains("description: write"),
        "{}",
        results[0].1
    );

    // Unknown skill is a recoverable error listing available skills.
    let unknown = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    let load = unknown.get("load_skill").unwrap();
    let ctx = h
        .runtime
        .tool_context(&st, h.loop_.registry.skills())
        .unwrap();
    let err = load
        .execute(&ctx, serde_json::json!({"name": "nope"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown skill"));
    assert!(err.to_string().contains("pytest"));
}

/// Plan table + spec: approval Ask resolution through the runtime
/// (auto_approve=false → deny becomes an observation).
#[tokio::test]
async fn ask_resolves_via_runtime() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response(
                "t1",
                "shell",
                serde_json::json!({"command": "curl example.com"}),
            ),
            text_response("no network needed"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    // Default mode + destructive shell without a matching rule → Ask.
    h.runtime = InMemoryRuntime::new(llm.clone(), h.backend.clone(), h.artifacts.clone(), NOW())
        .with_approvals(ApprovalResolver::AutoApprove(false));

    let mut st = session(&h, "sess-ask");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert!(results[0].2, "Ask+deny must be an is_error observation");
    assert!(results[0].1.contains("denied"), "{}", results[0].1);
}

trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T> Pipe for T {}

/// A task budget caps a CLONE of the loop; the cached loop keeps its own
/// limits (the Session applies the budget per run).
#[test]
fn task_budget_caps_a_cloned_loop() {
    let llm = Arc::new(RecordingMockLlm::new("mock-a", vec![text_response("done")]));
    let h = build_harness(llm, limits(), 10_000, 4096);
    let capped = h.loop_.with_budget(&TaskBudget {
        max_turns: Some(3),
        max_total_tokens: Some(1_000),
        max_cost_usd: Some(0.5),
        max_duration_secs: Some(60),
    });
    assert_eq!(capped.limits.max_turns, 3);
    assert_eq!(capped.limits.max_total_tokens, 1_000);
    assert_eq!(capped.limits.max_cost_usd, 0.5);
    assert_eq!(capped.limits.max_duration_secs, 60);
    // The base loop is untouched.
    assert_eq!(h.loop_.limits.max_turns, 50);
    assert_eq!(
        h.loop_.limits.max_total_tokens,
        Limits::default().max_total_tokens
    );
}

/// The budget stops the run as `Incomplete` (the usable wrap-up), never
/// `Failed`, and never runs more turns than the ceiling allows.
#[tokio::test]
async fn task_budget_stops_the_loop_with_a_wrap_up() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response(
                "t1",
                "read_file",
                serde_json::json!({"path": "missing.txt"}),
            ),
            text_response("stopped early"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let loop_ = h.loop_.with_budget(&TaskBudget {
        max_turns: Some(1),
        ..Default::default()
    });
    let mut st = session(&h, "sess-budget");
    start(&h, &mut st).await;

    let outcome = loop_.drive(&h.runtime, &mut st).await.unwrap();
    let RunOutcome::Incomplete(wrap) = outcome else {
        panic!("expected Incomplete, got {outcome:?}");
    };
    assert_eq!(wrap.trigger, the_loop_harness::StopTrigger::MaxTurns);
    assert_eq!(wrap.summary, "stopped early");
    assert_eq!(st.turn, 1, "exactly one turn before the ceiling");
    assert_eq!(llm.request_count(), 2, "one turn + one wrap-up call");
}

/// Child grants are sliced from the budget-capped limits, so a subagent can
/// never be handed more than the task allows.
#[test]
fn child_slice_is_capped_by_the_task_budget() {
    let mut st = the_loop_harness::LoopState::new("sess-slice", "main", common::NOW());
    st.budget = Some(TaskBudget {
        max_total_tokens: Some(100),
        ..Default::default()
    });
    let base = Limits::default();
    let capped = the_loop_harness::limits_for_state(&base, &st);
    let slice = the_loop_harness::budget_slice(&capped, &st, 0.0);
    assert_eq!(slice.max_total_tokens, 100);
    assert!(
        slice.max_total_tokens < the_loop_harness::budget_slice(&base, &st, 0.0).max_total_tokens
    );
}
