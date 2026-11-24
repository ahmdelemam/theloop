//! canonical ↔ OpenAI chat-completions wire format (shared by the
//! CommandCode gateway and the OpenAI-compatible adapter).

use serde_json::{Value, json};

use crate::error::{LlmError, LlmErrorKind};
use crate::request::{ModelRequest, ResponseFormat, ToolChoice};
use the_loop_types::{
    ContentBlock, ImageSource, Message, ModelResponse, Role, StopReason, ToolResultPart, Usage,
};

/// Build the request body for `POST {base}/chat/completions`.
pub fn build_body(req: &ModelRequest, provider_id: &str) -> Value {
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_output_tokens,
    });

    let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(json!({ "role": "system", "content": req.system }));
    }
    for msg in &req.messages {
        messages.extend(message_to_wire(msg, provider_id));
    }
    body["messages"] = Value::Array(messages);

    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    match req.tool_choice {
        ToolChoice::Auto => {}
        ToolChoice::None => body["tool_choice"] = json!("none"),
        ToolChoice::Required => body["tool_choice"] = json!("required"),
        ToolChoice::Named => {} // needs a name; set via caller — kept for v1 completeness
    }

    if let Some(parallel) = req.parallel_tool_calls {
        body["parallel_tool_calls"] = json!(parallel);
    }

    if let Some(fmt) = &req.response_format {
        match fmt {
            ResponseFormat::JsonObject => {
                body["response_format"] = json!({ "type": "json_object" });
            }
            ResponseFormat::JsonSchema {
                name,
                schema,
                strict,
            } => {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": name,
                        "schema": schema,
                        "strict": strict,
                    }
                });
            }
        }
    }

    if let Some(effort) = &req.reasoning_effort {
        body["reasoning_effort"] = json!(match effort {
            crate::request::ReasoningEffort::Low => "low",
            crate::request::ReasoningEffort::Medium => "medium",
            crate::request::ReasoningEffort::High => "high",
        });
    }

    body
}

/// One canonical message → wire form. `Reasoning` blocks are stripped when
/// their provider differs from the request's provider, and unsupported by
/// chat completions anyway (spec §2 mapping table).
/// One canonical message → wire messages. Usually a single object; a
/// `role: tool` message with N results expands to N `{role: tool}` objects
/// (OpenAI shape requires one per call — a nested array inside `messages`
/// is rejected by the gateway as "expected object, received array").
fn message_to_wire(msg: &Message, provider_id: &str) -> Vec<Value> {
    match msg.role {
        Role::System => vec![json!({ "role": "system", "content": text_join(msg) })],
        Role::User => {
            // Mixed text/image content becomes a parts array; pure text —
            // including multi-block text (tail reminders are appended as a
            // second block) — is joined into ONE string. Some backends
            // (deepseek-v4-flash) reject `content` arrays outright with
            // "expected object, received array".
            let text_parts: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(json!({ "type": "text", "text": text })),
                    _ => None,
                })
                .collect();
            let image_parts: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Image { media_type, data } => {
                        let url = match data {
                            ImageSource::Url(u) => u.clone(),
                            ImageSource::Base64(b64) => format!("data:{media_type};base64,{b64}"),
                        };
                        Some(json!({ "type": "image_url", "image_url": { "url": url } }))
                    }
                    _ => None,
                })
                .collect();
            if image_parts.is_empty() {
                let joined: String = text_parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                vec![json!({ "role": "user", "content": joined })]
            } else {
                let mut parts = text_parts;
                parts.extend(image_parts);
                vec![json!({ "role": "user", "content": parts })]
            }
        }
        Role::Assistant => {
            let tool_calls: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".into()) }
                    })),
                    ContentBlock::Reasoning { provider, .. } if provider == provider_id => None,
                    _ => None,
                })
                .collect();
            let text: Vec<&str> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if !tool_calls.is_empty() {
                vec![
                    json!({ "role": "assistant", "content": text.join(""), "tool_calls": tool_calls }),
                ]
            } else {
                vec![json!({ "role": "assistant", "content": text.join("") })]
            }
        }
        // `role: tool` messages (spec: tool results arrive as `role: tool`,
        // one per tool call, all results in original call order).
        Role::Tool => {
            let mut calls: Vec<Value> = Vec::new();
            for b in &msg.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = b
                {
                    let text: String = content
                        .iter()
                        .filter_map(|p| match p {
                            ToolResultPart::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut obj =
                        json!({ "role": "tool", "tool_call_id": tool_use_id, "content": text });
                    if *is_error {
                        obj["content"] = json!(format!("ERROR: {text}"));
                    }
                    calls.push(obj);
                }
            }
            calls
        }
    }
}

fn text_join(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn readable_reasoning(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
        Value::Object(map) => {
            for key in ["thinking", "text", "content", "summary"] {
                if let Some(text) = map.get(key).and_then(|item| item.as_str()) {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Map OpenAI `finish_reason` to canonical `StopReason` (spec §2 table).
pub fn map_finish_reason(reason: Option<&str>) -> StopReason {
    match reason {
        None => StopReason::EndTurn,
        Some("stop") => StopReason::EndTurn,
        Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::ContentFilter,
        Some(other) => StopReason::Other(other.to_string()),
    }
}

/// Parse an OpenAI chat-completions response JSON into a canonical
/// `ModelResponse`. `provider_id` names the reasoning-block owner.
pub fn parse_response(body: &Value, provider_id: &str) -> Result<ModelResponse, LlmError> {
    let choice = body
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| LlmError::new(LlmErrorKind::Transient, "response has no choices"))?;

    let message = choice
        .get("message")
        .ok_or_else(|| LlmError::new(LlmErrorKind::Transient, "choice has no message"))?;

    let mut blocks: Vec<ContentBlock> = Vec::new();

    if let Some(text) = message.get("content").and_then(|c| c.as_str()) {
        if !text.is_empty() {
            blocks.push(ContentBlock::text(text));
        }
    }

    if let Some(calls) = message.get("tool_calls").and_then(|c| c.as_array()) {
        for call in calls {
            let Some(function) = call.get("function") else {
                continue;
            };
            let id = call
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let name = function
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            // Chat Completions carries tool args as a JSON *string*; canonical
            // blocks carry a parsed Value (spec §2 mapping).
            let input: Value = match function.get("arguments") {
                Some(Value::String(s)) if s.trim().is_empty() => json!({}),
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(json!({ "raw": s })),
                Some(v) => v.clone(),
                None => json!({}),
            };
            blocks.push(ContentBlock::tool_use(id, name, input));
        }
    }

    // Reasoning: chat completions can't round-trip it (spec §2) — but some
    // gateways attach `reasoning_content` or `reasoning`. Keep the payload
    // opaque and copy readable text into `summary` for the transcript.
    if let Some(rc) = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
    {
        blocks.push(ContentBlock::Reasoning {
            provider: provider_id.to_string(),
            summary: readable_reasoning(rc),
            opaque: rc.clone(),
        });
    }

    let stop_reason = map_finish_reason(choice.get("finish_reason").and_then(|v| v.as_str()));

    let usage_raw = body.get("usage");
    let usage = Usage {
        input_tokens: usage_raw
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        output_tokens: usage_raw
            .and_then(|u| u.get("completion_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cached_input_tokens: usage_raw
            .and_then(|u| u.get("prompt_tokens_details"))
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cache_write_tokens: 0,
        reasoning_tokens: usage_raw
            .and_then(|u| u.get("completion_tokens_details"))
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    };

    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    Ok(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: blocks,
        },
        stop_reason,
        usage,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reason_maps_to_stop_reason() {
        assert_eq!(map_finish_reason(Some("stop")), StopReason::EndTurn);
        assert_eq!(map_finish_reason(Some("tool_calls")), StopReason::ToolUse);
        assert_eq!(map_finish_reason(Some("length")), StopReason::MaxTokens);
        assert_eq!(
            map_finish_reason(Some("content_filter")),
            StopReason::ContentFilter
        );
        assert_eq!(
            map_finish_reason(Some("weird")),
            StopReason::Other("weird".into())
        );
    }

    #[test]
    fn tool_args_string_roundtrip() {
        let body = json!({
            "model": "gpt-5.5",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "shell", "arguments": "{\"cmd\":\"ls -la\",\"n\":3}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
        });
        let resp = parse_response(&body, "commandcode").unwrap();
        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        let tool_use = resp.message.tool_uses().next().unwrap();
        match tool_use {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_1");
                assert_eq!(name, "shell");
                assert_eq!(input["cmd"], "ls -la");
                assert_eq!(input["n"], 3);
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn usage_parses_cached_and_reasoning_tokens() {
        let body = json!({
            "model": "m",
            "choices": [{ "message": { "role": "assistant", "content": "hi" }, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 80 },
                "completion_tokens_details": { "reasoning_tokens": 12 }
            }
        });
        let resp = parse_response(&body, "commandcode").unwrap();
        assert_eq!(resp.usage.input_tokens, 100);
        assert_eq!(resp.usage.cached_input_tokens, 80);
        assert_eq!(resp.usage.reasoning_tokens, 12);
        assert_eq!(resp.usage.output_tokens, 20);
        assert_eq!(resp.usage.total_input(), 180);
    }

    #[test]
    fn tool_result_wire_expands_to_one_object_per_result() {
        let msg = Message::tool_results(vec![
            ContentBlock::tool_result("call_9", "out", false),
            ContentBlock::tool_result("call_10", "err", true),
        ]);
        let wire = message_to_wire(&msg, "commandcode");
        // One OBJECT per tool result — never a nested array inside messages.
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["role"], "tool");
        assert_eq!(wire[0]["tool_call_id"], "call_9");
        assert_eq!(wire[0]["content"], "out");
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["tool_call_id"], "call_10");
        assert_eq!(wire[1]["content"], "ERROR: err");
    }

    #[test]
    fn reasoning_content_is_visible_thinking() {
        let body = json!({
            "model": "m",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "the answer",
                    "reasoning_content": "look at the tests first"
                },
                "finish_reason": "stop"
            }]
        });
        let resp = parse_response(&body, "commandcode").unwrap();
        assert_eq!(resp.message.visible_text(), "the answer");
        assert_eq!(resp.message.thinking_text(), "look at the tests first");
    }

    #[test]
    fn reasoning_stripped_on_wire() {
        let msg = Message::assistant(vec![ContentBlock::Reasoning {
            provider: "commandcode".into(),
            summary: None,
            opaque: json!({"x": 1}),
        }]);
        let wire = message_to_wire(&msg, "commandcode");
        assert_eq!(wire[0]["content"], "");
    }

    #[test]
    fn multi_block_text_user_message_joins_to_string() {
        // Tail reminders arrive as a second text block; some backends
        // (deepseek-v4-flash) reject content arrays — pure text must go out
        // as ONE string.
        let msg = Message::user_with_blocks(vec![
            ContentBlock::text("the task"),
            ContentBlock::text("<system-reminder>scratchpad excerpt</system-reminder>"),
        ]);
        let wire = message_to_wire(&msg, "commandcode");
        let content = wire[0]["content"]
            .as_str()
            .expect("content must be a string");
        assert!(content.contains("the task"));
        assert!(content.contains("<system-reminder>"));
    }
}
