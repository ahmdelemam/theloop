//! Spec conformance tests (agent-loop-spec §14), run against
//! `InMemoryRuntime`. Re-run in Phase 3 against `RestateRuntime`.
//!
//! `replay_no_duplicate_effects` is NOT implemented here — it requires
//! killing a Restate invocation mid-turn and asserting no second LLM charge /
//! container; that is a Phase 3 (durable execution) test, not an in-memory
//! one. Documented in the PR body.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use the_loop_harness::{
    AgentRuntime, Hook, HookRegistry, Limits, PermissionPolicy, RunOutcome, StopDecision,
    StopTrigger, Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolRegistry,
    ToolSpec,
};
use the_loop_llm::{ModelRequest, ToolChoice};
use the_loop_types::{ContentBlock, Message, ModelResponse, Role, StopReason, Usage};

fn limits() -> Limits {
    Limits {
        max_turns: 50,
        max_stop_hook_retries: 3,
        ..Default::default()
    }
}

fn truncated_tool_response(id: &str, name: &str, input: serde_json::Value) -> ModelResponse {
    ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, name, input)],
        },
        stop_reason: StopReason::MaxTokens,
        usage: Usage {
            output_tokens: 10,
            ..Default::default()
        },
        model: "mock".into(),
    }
}

/// 1. Every tool use gets exactly one result — including deny, unknown-tool,
/// and timeout paths (spec §14).
#[tokio::test(flavor = "multi_thread")]
async fn every_tool_use_gets_result() {
    // SlowTool: timeout 100ms, sleeps 500ms → the runtime kills it.
    struct SlowTool {
        spec: ToolSpec,
    }
    #[async_trait::async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(ToolOutput::new("too late"))
        }
    }
    let slow = SlowTool {
        spec: ToolSpec {
            name: "slow_tool".into(),
            description: "slow".into(),
            input_schema: serde_json::json!({"type": "object"}),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_millis(100),
            max_output_tokens: 100,
        },
    };

    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            // Turn 0: four calls — ok read, denied shell, unknown tool, timeout.
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_use(
                            "t1",
                            "read_file",
                            serde_json::json!({"path": "f.txt"}),
                        ),
                        ContentBlock::tool_use(
                            "t2",
                            "shell",
                            serde_json::json!({"command": "rm -rf /"}),
                        ),
                        ContentBlock::tool_use("t3", "no_such_tool", serde_json::json!({})),
                        ContentBlock::tool_use("t4", "slow_tool", serde_json::json!({})),
                    ],
                },
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            },
            text_response("all done"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    h.loop_.permissions = Arc::new(PermissionPolicy::default().deny_rule("shell(rm*)").unwrap());
    let mut registry = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    registry.register(Arc::new(slow));
    h.loop_.registry = Arc::new(registry);

    let mut st = session(&h, "sess-every");
    start(&h, &mut st).await;

    // Put a file in place for the ok read.
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"hello")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;

    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");
    // Exactly one tool message with 4 results in original order.
    let tool_messages: Vec<&Message> = st
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tool_messages.len(), 1);
    let results = result_text(tool_messages[0]);
    assert_eq!(results.len(), 4);
    assert_eq!(
        results
            .iter()
            .map(|(id, _, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["t1", "t2", "t3", "t4"]
    );
    // t1 ok: file content in result.
    assert!(!results[0].2 && results[0].1.contains("hello"));
    // t2 denied: is_error.
    assert!(results[1].2 && results[1].1.contains("denied by policy"));
    // t3 unknown: is_error.
    assert!(results[2].2 && results[2].1.contains("unknown tool"));
    // t4 timeout: is_error.
    assert!(results[3].2 && results[3].1.contains("timed out"));
}

/// 2. A denied tool is an observation — the loop continues (spec §14).
#[tokio::test]
async fn denied_tool_is_observation() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response("t1", "shell", serde_json::json!({"command": "rm -rf /"})),
            text_response("recovered by using another approach"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    h.loop_.permissions = Arc::new(PermissionPolicy::default().deny_rule("shell(rm*)").unwrap());
    let mut st = session(&h, "sess-deny");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Done(final_answer) = outcome else {
        panic!("expected Done, got {outcome:?}");
    };
    assert!(final_answer.text.contains("recovered"));
    // The model saw the denial as an error result.
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert_eq!(results.len(), 1);
    assert!(results[0].2, "denial must be is_error");
    assert!(results[0].1.contains("denied by policy"));
}

/// 3. Schema errors go back as observations; the next turn can repair (spec §14).
#[tokio::test]
async fn invalid_args_repair() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            // Missing required path → schema error result.
            tool_response("t1", "read_file", serde_json::json!({"offset": 1})),
            // Repaired call.
            tool_response("t2", "read_file", serde_json::json!({"path": "f.txt"})),
            text_response("repaired"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-repair");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"content here")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;

    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");
    let tool_messages: Vec<&Message> = st
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tool_messages.len(), 2);
    let r1 = result_text(tool_messages[0]);
    assert!(r1[0].2, "schema violation must be is_error");
    assert!(
        r1[0].1.contains("path"),
        "error should name the missing field: {}",
        r1[0].1
    );
    let r2 = result_text(tool_messages[1]);
    assert!(!r2[0].2 && r2[0].1.contains("content here"));
}

/// 4. Consecutive read-only calls overlap in time; results in call order (§14).
#[tokio::test(flavor = "multi_thread")]
async fn parallel_read_only_batch() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_use("p1", "probe_read", serde_json::json!({"x": "a"})),
                        ContentBlock::tool_use("p2", "probe_read", serde_json::json!({"x": "b"})),
                    ],
                },
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            },
            text_response("done"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut registry = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    registry.register(Arc::new(ProbeTool::new("probe_read", true, 250)));
    h.loop_.registry = Arc::new(registry);

    let mut st = session(&h, "sess-parallel");
    start(&h, &mut st).await;
    let t0 = Instant::now();
    let outcome = drive(&h, &mut st).await;
    let elapsed = t0.elapsed();

    assert!(matches!(outcome, RunOutcome::Done(_)));
    // Two 250ms sleeps overlapped: 250 ≤ t < 500ms.
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed < Duration::from_millis(500),
        "read-only batch should overlap (elapsed {elapsed:?})"
    );
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert_eq!(
        results
            .iter()
            .map(|(id, _, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["p1", "p2"],
        "results must come back in original call order"
    );
    assert!(results[0].1.contains("saw a") && results[1].1.contains("saw b"));
}

/// 5. Writes and shell are sequential — never overlap (spec §14).
#[tokio::test(flavor = "multi_thread")]
async fn writes_are_sequential() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_use("w1", "probe_write", serde_json::json!({"x": "1"})),
                        ContentBlock::tool_use("w2", "probe_write", serde_json::json!({"x": "2"})),
                    ],
                },
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            },
            text_response("done"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut registry = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    registry.register(Arc::new(ProbeTool::new("probe_write", false, 200)));
    h.loop_.registry = Arc::new(registry);

    let mut st = session(&h, "sess-sequential");
    start(&h, &mut st).await;
    let t0 = Instant::now();
    let outcome = drive(&h, &mut st).await;
    let elapsed = t0.elapsed();

    assert!(matches!(outcome, RunOutcome::Done(_)));
    assert!(
        elapsed >= Duration::from_millis(380),
        "writes must run sequentially (elapsed {elapsed:?})"
    );
}

/// 6. MaxTokens on plain text → "continue exactly where you stopped" (spec §14).
#[tokio::test]
async fn max_tokens_text_continues() {
    let partial = ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "partial answer trunca".into(),
            }],
        },
        stop_reason: StopReason::MaxTokens,
        usage: Usage::default(),
        model: "mock".into(),
    };
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![partial, text_response("finished answer")],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-texttrunc");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Done(final_answer) = outcome else {
        panic!("expected Done, got {outcome:?}");
    };
    assert!(final_answer.text.contains("finished answer"));
    let recorded = llm.requests();
    assert_eq!(recorded.len(), 2);
    let second_serialized = serde_json::to_string(&recorded[1].messages).unwrap();
    assert!(
        second_serialized.contains("continue exactly where you stopped"),
        "{second_serialized}"
    );
    assert!(second_serialized.contains("partial answer trunca"));
}

/// 7. MaxTokens mid tool call → error result + one retry with doubled
/// max_output_tokens (spec §14).
#[tokio::test]
async fn max_tokens_tool_retry() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            truncated_tool_response("t1", "read_file", serde_json::json!({"path": "f.txt"})),
            tool_response("t2", "read_file", serde_json::json!({"path": "f.txt"})),
            text_response("retried fine"),
        ],
    ));
    // max_output 8192 → base 4096, retry 8192.
    let h = build_harness(llm.clone(), limits(), 10_000, 8192);
    let mut st = session(&h, "sess-tooltrunc");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"data")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;

    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");
    let recorded = llm.requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].max_output_tokens, 4096);
    assert_eq!(
        recorded[1].max_output_tokens, 8192,
        "retry must double max_output_tokens"
    );
    // The truncated call got paired with an is_error result.
    let first_tool = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let r = result_text(first_tool);
    assert!(r[0].2 && r[0].1.contains("truncated"));
    // The retry nudge is in the history the model saw.
    let ser = serde_json::to_string(&recorded[1].messages).unwrap();
    assert!(ser.contains("truncated"), "{ser}");
}

/// 8. max_turns → one tool-less wrap-up call, status Incomplete (spec §14).
#[tokio::test]
async fn max_turns_wraps_up() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response(
                "t1",
                "write_todos",
                serde_json::json!({"todos": [{"text": "task", "status": "pending"}]}),
            ),
            text_response("summary: half done, next is X"),
        ],
    ));
    let h = build_harness(
        llm.clone(),
        Limits {
            max_turns: 1,
            ..limits()
        },
        10_000,
        4096,
    );
    let mut st = session(&h, "sess-wrap");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Incomplete(wrap) = outcome else {
        panic!("expected Incomplete, got {outcome:?}");
    };
    assert_eq!(wrap.trigger, StopTrigger::MaxTurns);
    assert!(wrap.summary.contains("half done"));
    assert_eq!(st.status, the_loop_types::TaskStatus::Incomplete);
    // The wrap-up call had no tools.
    let recorded = llm.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].tool_choice, ToolChoice::None);
    assert!(recorded[1].tools.is_empty());
    // The wrap-up prompt asks for a status summary.
    let ser = serde_json::to_string(&recorded[1].messages).unwrap();
    assert!(ser.contains("status summary"), "{ser}");
}

/// 9. Doom loop: warning at 3 repeats, wrap-up at 5 (spec §14).
#[tokio::test]
async fn doom_loop_detected() {
    let script: Vec<ModelResponse> = (0..5)
        .map(|_| tool_response("t", "read_file", serde_json::json!({"path": "f.txt"})))
        .chain(std::iter::once(text_response("doom summary")))
        .collect();
    let llm = Arc::new(RecordingMockLlm::new("mock-a", script));
    let h = build_harness(
        llm.clone(),
        Limits {
            doom_loop_warn: 3,
            doom_loop_stop: 5,
            ..limits()
        },
        10_000,
        4096,
    );
    let mut st = session(&h, "sess-doom");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"same file")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;

    let RunOutcome::Incomplete(wrap) = outcome else {
        panic!("expected Incomplete, got {outcome:?}");
    };
    assert_eq!(wrap.trigger, StopTrigger::DoomLoop);
    assert_eq!(wrap.summary, "doom summary");
    // A warning was injected after the 3rd repeat.
    let warned = st.messages.iter().any(|m| {
        m.text()
            .map(|t| t.contains("Change your approach"))
            .unwrap_or(false)
    });
    assert!(warned, "expected a doom-loop warning message in history");
    // Exactly 5 tool turns + 1 wrap-up call.
    assert_eq!(llm.requests().len(), 6);
}

/// 10. Stop hook forces continuation, capped at max_stop_hook_retries (§14).
#[tokio::test]
async fn stop_hook_forces_continue() {
    struct NeverStop;
    #[async_trait::async_trait]
    impl Hook for NeverStop {
        async fn stop(
            &self,
            _st: &the_loop_harness::LoopState,
        ) -> Result<StopDecision, the_loop_harness::HarnessError> {
            Ok(StopDecision::Continue("tests are failing; fix them".into()))
        }
    }
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            text_response("done 1"),
            text_response("done 2"),
            text_response("done 3"),
        ],
    ));
    let mut h = build_harness(
        llm.clone(),
        Limits {
            max_stop_hook_retries: 2,
            ..limits()
        },
        10_000,
        4096,
    );
    let mut hooks = HookRegistry::new();
    hooks.push(Arc::new(NeverStop));
    h.loop_.hooks = Arc::new(hooks);

    let mut st = session(&h, "sess-stophook");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;

    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");
    // Two injections, then the cap forces Done.
    let injected = st
        .messages
        .iter()
        .filter(|m| m.role == Role::User && m.text().unwrap_or("").contains("tests are failing"))
        .count();
    assert_eq!(
        injected, 2,
        "hook continue is capped at max_stop_hook_retries"
    );
    assert_eq!(llm.requests().len(), 3);
}

/// 11. Serialized tools + system are byte-identical across turns (§14).
#[tokio::test]
async fn prefix_stable_across_turns() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response("t1", "read_file", serde_json::json!({"path": "f.txt"})),
            tool_response(
                "t2",
                "write_todos",
                serde_json::json!({"todos": [{"text": "x", "status": "pending"}]}),
            ),
            text_response("final"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-prefix");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"data")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let recorded = llm.requests();
    assert_eq!(recorded.len(), 3);
    for pair in [(&recorded[0], &recorded[1]), (&recorded[1], &recorded[2])] {
        assert_eq!(
            pair.0.system, pair.1.system,
            "system prompt must be byte-stable"
        );
        assert_eq!(
            serde_json::to_string(&pair.0.tools).unwrap(),
            serde_json::to_string(&pair.1.tools).unwrap(),
            "tool list must be byte-stable"
        );
    }
    // The tail reminder must never leak into the system prompt.
    assert!(!recorded[0].system.contains("system-reminder"));
    assert!(!recorded[0].system.contains("budget left"));
    // But it IS on the newest message.
    let first_ser = serde_json::to_string(&recorded[0].messages).unwrap();
    assert!(first_ser.contains("system-reminder"), "{first_ser}");
}

/// 12. Large outputs spill to artifacts with a one-line pointer (spec §14/§5.4).
#[tokio::test]
async fn spill_large_output() {
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            tool_response("big1", "big_output", serde_json::json!({})),
            text_response("done"),
        ],
    ));
    let mut h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut registry = ToolRegistry::builtin(h.loop_.registry.skills().clone());
    registry.register(Arc::new(BigOutputTool::new(50_000)));
    h.loop_.registry = Arc::new(registry);

    let mut st = session(&h, "sess-spill");
    start(&h, &mut st).await;
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let results = result_text(tool_msg);
    assert_eq!(results.len(), 1);
    assert!(!results[0].2);
    let text = &results[0].1;
    assert!(text.contains("[truncated:"), "{text}");
    assert!(text.contains("tool-outputs/big1.txt"), "{text}");
    assert!(
        text.len() < 10_000,
        "stub should be small, got {}",
        text.len()
    );
    // Full output lives in the artifact.
    let full = h
        .artifacts
        .read_tool_output("sess-spill", "tool-outputs/big1.txt")
        .unwrap()
        .expect("artifact must exist");
    assert_eq!(full.len(), 50_000);
}

/// 13. Reasoning blocks round-trip to the same provider and are stripped for
/// another (spec §14, asserted via what the mock provider received).
#[tokio::test]
async fn reasoning_round_trip() {
    let reasoning_a = ContentBlock::Reasoning {
        provider: "mock-a".into(),
        summary: Some("thinking about the file".into()),
        opaque: serde_json::json!({"sig": "abc"}),
    };
    let reasoning_b = ContentBlock::Reasoning {
        provider: "mock-b".into(),
        summary: Some("other provider thoughts".into()),
        opaque: serde_json::json!({"sig": "def"}),
    };
    let llm = Arc::new(RecordingMockLlm::new(
        "mock-a",
        vec![
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        reasoning_a.clone(),
                        ContentBlock::tool_use(
                            "t1",
                            "read_file",
                            serde_json::json!({"path": "f.txt"}),
                        ),
                    ],
                },
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            },
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        reasoning_b.clone(),
                        ContentBlock::tool_use(
                            "t2",
                            "write_todos",
                            serde_json::json!({"todos": [{"text": "x", "status": "pending"}]}),
                        ),
                    ],
                },
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                model: "mock".into(),
            },
            text_response("done"),
        ],
    ));
    let h = build_harness(llm.clone(), limits(), 10_000, 4096);
    let mut st = session(&h, "sess-reasoning");
    start(&h, &mut st).await;
    let ctx = h
        .runtime
        .tool_context(&session(&h, "x"), h.loop_.registry.skills())
        .unwrap();
    h.backend
        .write_file(&ctx.sandbox, "f.txt", b"data")
        .await
        .unwrap();
    let outcome = drive(&h, &mut st).await;
    assert!(matches!(outcome, RunOutcome::Done(_)));

    let recorded = llm.requests();
    assert_eq!(recorded.len(), 3);

    fn count_reasoning(req: &ModelRequest) -> Vec<serde_json::Value> {
        req.messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Reasoning { opaque, .. } => Some(opaque.clone()),
                _ => None,
            })
            .collect()
    }

    // Request 2 (same provider): reasoning_a round-tripped verbatim.
    let in_req2 = count_reasoning(&recorded[1]);
    assert_eq!(in_req2, vec![serde_json::json!({"sig": "abc"})]);

    // Request 3: mock-a's block kept, mock-b's stripped.
    let in_req3 = count_reasoning(&recorded[2]);
    assert_eq!(in_req3, vec![serde_json::json!({"sig": "abc"})]);
}
