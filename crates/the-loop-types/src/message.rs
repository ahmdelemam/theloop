//! Canonical, provider-neutral message model (agent-loop-spec.md §2).
//!
//! Chat Completions alone cannot represent everything modern models need to
//! round-trip across tool turns (reasoning blocks, cached-token accounting),
//! so the harness owns these types and adapters translate. Adapters MUST
//! round-trip `ContentBlock::Reasoning` verbatim to the same provider.

use serde::{Deserialize, Serialize};

/// Speaker of a message in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// One message in the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentBlock::text(text)],
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::text(text)],
        }
    }

    /// User message from pre-built content blocks (e.g. task + tail reminder).
    pub fn user_with_blocks(blocks: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content: blocks,
        }
    }

    pub fn assistant(blocks: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content: blocks,
        }
    }

    /// Build a `role: tool` message wrapping tool results (spec §3: ALL
    /// results in original call order).
    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Tool,
            content: results,
        }
    }

    /// Text content of the message, if it is a single text block.
    pub fn text(&self) -> Option<&str> {
        match self.content.as_slice() {
            [ContentBlock::Text { text }] => Some(text),
            _ => None,
        }
    }

    /// Visible assistant or user text, joined across text blocks.
    ///
    /// A reasoning model often returns thinking plus text in one message.
    /// [`Self::text`] stays single-block so callers that require that shape
    /// do not change. This is the text a person should read.
    pub fn visible_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Readable thinking. Prefers the summary, then a string the provider
    /// left in the opaque payload. Signatures and other opaque objects stay
    /// out of the transcript.
    pub fn thinking_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Reasoning {
                    summary, opaque, ..
                } => {
                    let summary = summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());
                    if let Some(summary) = summary {
                        return Some(summary.to_string());
                    }
                    opaque_thinking(opaque)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Tool-use blocks in this message.
    pub fn tool_uses(&self) -> impl Iterator<Item = &ContentBlock> {
        self.content
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
    }
}

/// Where image data comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum ImageSource {
    Url(String),
    Base64(String),
}

/// One part of a tool result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum ToolResultPart {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: ImageSource,
    },
}

/// A content block within a message. Only this set exists — adapters translate
/// provider-specific shapes into it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: ImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Vec<ToolResultPart>,
        is_error: bool,
    },
    /// Opaque provider reasoning. Adapters MUST round-trip it verbatim to the
    /// same provider, and MUST strip it when `provider` differs from the
    /// current request's provider (spec §2 rule).
    Reasoning {
        provider: String,
        summary: Option<String>,
        opaque: serde_json::Value,
    },
}

fn opaque_thinking(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
        serde_json::Value::Object(map) => {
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

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn tool_use(
        id: impl Into<String>,
        name: impl Into<String>,
        input: serde_json::Value,
    ) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    pub fn tool_result(
        tool_use_id: impl Into<String>,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: vec![ToolResultPart::Text { text: text.into() }],
            is_error,
        }
    }
}

/// Why the model stopped producing output (spec §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    ContentFilter,
    Refusal,
    Other(String),
}

/// Token usage with cache and reasoning accounting (spec §2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cache read (prompt cache hits).
    pub cached_input_tokens: u64,
    /// Cache write (cache miss, tokens stored).
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
}

impl Usage {
    /// Input tokens as charged against the context window.
    pub fn total_input(&self) -> u64 {
        self.input_tokens + self.cached_input_tokens
    }

    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
    }
}

/// A completed model turn (spec §2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    /// Always `Role::Assistant`.
    pub message: Message,
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// Resolved provider model id, for traces and cost accounting.
    pub model: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_text_single_block() {
        let m = Message::user("hello");
        assert_eq!(m.text(), Some("hello"));
    }

    #[test]
    fn visible_text_keeps_the_answer_beside_thinking() {
        let message = Message::assistant(vec![
            ContentBlock::Reasoning {
                provider: "commandcode".into(),
                summary: Some("check the file first".into()),
                opaque: serde_json::json!({"signature": "sig"}),
            },
            ContentBlock::text("the file is empty"),
        ]);
        assert_eq!(message.text(), None);
        assert_eq!(message.visible_text(), "the file is empty");
        assert_eq!(message.thinking_text(), "check the file first");
    }

    #[test]
    fn thinking_text_reads_a_string_payload_when_summary_is_empty() {
        let message = Message::assistant(vec![ContentBlock::Reasoning {
            provider: "commandcode".into(),
            summary: None,
            opaque: serde_json::json!("step through the tests"),
        }]);
        assert_eq!(message.thinking_text(), "step through the tests");
    }

    #[test]
    fn tool_uses_iterates_blocks() {
        let m = Message::assistant(vec![
            ContentBlock::tool_use("t1", "read", serde_json::json!({})),
            ContentBlock::text("done"),
            ContentBlock::tool_use("t2", "write", serde_json::json!({})),
        ]);
        assert_eq!(m.tool_uses().count(), 2);
    }

    #[test]
    fn usage_total_input_includes_cache() {
        let u = Usage {
            input_tokens: 10,
            cached_input_tokens: 90,
            ..Default::default()
        };
        assert_eq!(u.total_input(), 100);
    }

    #[test]
    fn canonical_serde_roundtrip() {
        let resp = ModelResponse {
            message: Message::assistant(vec![
                ContentBlock::text("hi"),
                ContentBlock::tool_use("t1", "shell", serde_json::json!({"cmd": "ls"})),
            ]),
            stop_reason: StopReason::ToolUse,
            usage: Usage {
                input_tokens: 5,
                output_tokens: 7,
                ..Default::default()
            },
            model: "gpt-5.5".into(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: ModelResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
        assert_eq!(back.stop_reason, StopReason::ToolUse);
    }
}
