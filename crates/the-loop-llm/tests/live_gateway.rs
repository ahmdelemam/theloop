//! Live-gateway smoke tests. Skipped in CI and by default — run explicitly:
//!
//! ```bash
//! COMMANDCODE_API_KEY=... cargo test -p the-loop-llm -- --ignored live_gateway
//! ```
//!
//! Verifies the CommandCode adapter against the real API: catalog listing,
//! a chat completion round-trip, and tool-call parsing.

use the_loop_llm::LlmProvider;
use the_loop_llm::adapters::CommandCodeProvider;
use the_loop_llm::request::{ModelRequest, ToolSpecWire};
use the_loop_types::StopReason;
use the_loop_types::{ContentBlock, Message};

/// Join text blocks (a reasoning model may attach a `Reasoning` block too).
fn text_of(resp: &the_loop_types::ModelResponse) -> String {
    resp.message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn provider() -> Option<CommandCodeProvider> {
    if std::env::var("COMMANDCODE_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .is_none()
    {
        eprintln!("skipping: COMMANDCODE_API_KEY not set");
        return None;
    }
    CommandCodeProvider::from_env().ok()
}

#[tokio::test]
#[ignore = "requires COMMANDCODE_API_KEY — live gateway"]
async fn live_gateway_lists_models() {
    let Some(p) = provider() else { return };
    let models = p.list_models().await.expect("catalog call");
    assert!(!models.is_empty(), "gateway catalog must not be empty");
    // The gateway documents per-model capabilities; assert we parse them.
    assert!(models.iter().any(|m| m.context_length.is_some()));
}

#[tokio::test]
#[ignore = "requires COMMANDCODE_API_KEY — live gateway"]
async fn live_gateway_chat_completion() {
    let Some(p) = provider() else { return };
    let req = ModelRequest::new("deepseek/deepseek-v4-flash", "You are a concise assistant.")
        .with_messages(vec![Message::user("Reply with exactly: pong")])
        .with_max_output_tokens(1024);
    let resp = p.complete(req, None).await.expect("chat completion");
    let text = text_of(&resp).to_lowercase();
    assert!(text.contains("pong"), "unexpected reply: {text}");
    assert!(resp.usage.output_tokens > 0, "usage must be reported");
    assert_eq!(resp.model, "deepseek/deepseek-v4-flash");
}

#[tokio::test]
#[ignore = "requires COMMANDCODE_API_KEY — live gateway"]
async fn live_gateway_tool_call_roundtrip() {
    let Some(p) = provider() else { return };
    let tools = vec![ToolSpecWire {
        name: "get_weather".into(),
        description: "Get the weather for a city.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }),
    }];
    let req = ModelRequest::new(
        "deepseek/deepseek-v4-flash",
        "You must use tools to answer.",
    )
    .with_messages(vec![Message::user(
        "What is the weather in Paris? Use get_weather.",
    )])
    .with_tools(tools)
    .with_max_output_tokens(256);
    let resp = p.complete(req, None).await.expect("tool call");
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    let use_block = resp
        .message
        .tool_uses()
        .next()
        .expect("expected a tool_use block");
    match use_block {
        ContentBlock::ToolUse { name, input, .. } => {
            assert_eq!(name, "get_weather");
            assert!(input.get("city").is_some(), "city arg missing: {input}");
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires COMMANDCODE_API_KEY — live gateway"]
async fn live_gateway_multi_turn_tool_result_roundtrip() {
    let Some(p) = provider() else { return };
    let tools = vec![ToolSpecWire {
        name: "calculator".into(),
        description: "Evaluate an arithmetic expression.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "expr": { "type": "string" } },
            "required": ["expr"]
        }),
    }];
    // Turn 1: tool call. Regression net: the harness message model ships ALL
    // tool results of a turn as ONE Message; the wire layer must expand it to
    // one `{role: tool}` object per result — a nested array inside `messages`
    // makes the gateway 400 with "expected object, received array".
    let req1 = ModelRequest::new("deepseek/deepseek-v4-flash", "Use the calculator tool.")
        .with_messages(vec![Message::user("What is 6*7?")])
        .with_tools(tools.clone())
        .with_max_output_tokens(512);
    let r1 = p.complete(req1, None).await.expect("turn 1");
    assert_eq!(r1.stop_reason, StopReason::ToolUse);
    let tool_id = match r1.message.tool_uses().next().expect("tool use") {
        ContentBlock::ToolUse { id, .. } => id.clone(),
        other => panic!("expected ToolUse, got {other:?}"),
    };
    // Turn 2: the tool RESULT message, then the model must answer with text.
    let mut history = r1.message.content.clone();
    history.push(ContentBlock::tool_result(&tool_id, "42", false));
    let req2 = ModelRequest::new("deepseek/deepseek-v4-flash", "Use the calculator tool.")
        .with_messages(vec![
            Message::user("What is 6*7?"),
            Message::assistant(history),
        ])
        .with_tools(tools)
        .with_max_output_tokens(512);
    let r2 = p
        .complete(req2, None)
        .await
        .expect("turn 2 with tool result");
    assert_eq!(
        r2.stop_reason,
        StopReason::EndTurn,
        "model must finish after the tool result"
    );
    let text = r2
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(text.contains("42"), "unexpected final answer: {text}");
}
