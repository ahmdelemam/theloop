//! Stage 2: tool-result clearing (microcompact) — replace tool results older
//! than the last K turns with one-line stubs pointing at the spilled
//! artifact (phase-02 plan; spec §6.2). Breaks the prompt cache once per
//! batch, then stays stable. LLM compaction is Phase 6.

use std::collections::BTreeMap;

use the_loop_types::{ContentBlock, Role};

use crate::artifacts::ArtifactStore;
use crate::state::LoopState;
use crate::tools::output::clearing_stub;

/// Replace tool-result bodies for turns older than `current_turn - keep_turns`
/// with stubs. Returns the number of results cleared.
pub fn clear_tool_results(
    st: &mut LoopState,
    artifacts: &dyn ArtifactStore,
    keep_turns: u32,
) -> Result<u64, crate::error::HarnessError> {
    let cutoff = st.turn.saturating_sub(keep_turns);
    // tool_use_id → tool name, from assistant messages anywhere in history.
    let mut id_to_name: BTreeMap<String, String> = BTreeMap::new();
    for msg in &st.messages {
        if msg.role == Role::Assistant {
            for block in &msg.content {
                if let ContentBlock::ToolUse { id, name, .. } = block {
                    id_to_name.insert(id.clone(), name.clone());
                }
            }
        }
    }

    let mut cleared: u64 = 0;
    for (msg, turn) in st.messages.iter_mut().zip(st.message_turn.iter()) {
        if *turn >= cutoff || msg.role != Role::Tool {
            continue;
        }
        for block in &mut msg.content {
            let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
            else {
                continue;
            };
            if *is_error || content.is_empty() {
                continue;
            }
            let tool_name = id_to_name
                .get(tool_use_id)
                .map(String::as_str)
                .unwrap_or("tool");
            // Spill the full text so the stub pointer resolves.
            let text: String = content
                .iter()
                .filter_map(|p| match p {
                    the_loop_types::ToolResultPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() || text.starts_with("[cleared:") {
                continue; // already stubbed — never re-spill the stub
            }
            let artifact = artifacts.write_tool_output(&st.session_id, tool_use_id, &text)?;
            *content = vec![the_loop_types::ToolResultPart::Text {
                text: clearing_stub(tool_name, &artifact),
            }];
            cleared += 1;
        }
    }
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::FsArtifactStore;
    use chrono::Utc;
    use tempfile::tempdir;
    use the_loop_types::Message;

    #[test]
    fn clears_old_results_and_keeps_recent_turns() {
        let tmp = tempdir().unwrap();
        let store = FsArtifactStore::new(tmp.path());
        let mut st = LoopState::new("s", "a", Utc::now());
        st.turn = 5;
        // Turn 0: assistant tool use + tool result.
        st.turn = 0;
        st.push(Message::assistant(vec![ContentBlock::tool_use(
            "call_1",
            "grep",
            serde_json::json!({}),
        )]));
        st.push(Message::tool_results(vec![ContentBlock::tool_result(
            "call_1",
            "42 matches in src/",
            false,
        )]));
        // Turn 4: recent tool result (kept).
        st.turn = 4;
        st.push(Message::assistant(vec![ContentBlock::tool_use(
            "call_2",
            "read_file",
            serde_json::json!({}),
        )]));
        st.push(Message::tool_results(vec![ContentBlock::tool_result(
            "call_2",
            "recent content",
            false,
        )]));
        st.turn = 5;

        let cleared = clear_tool_results(&mut st, &store, 2).unwrap();
        assert_eq!(cleared, 1);

        let old = st.messages[1].content[0].clone();
        let ContentBlock::ToolResult { content, .. } = old else {
            panic!("expected tool result");
        };
        let text = match &content[0] {
            the_loop_types::ToolResultPart::Text { text } => text.clone(),
            _ => panic!("expected text part"),
        };
        assert!(text.contains("[cleared: grep"), "{text}");
        assert!(text.contains("tool-outputs/call_1.txt"), "{text}");

        // Recent result untouched.
        let recent = st.messages[3].content[0].clone();
        let ContentBlock::ToolResult { content, .. } = recent else {
            panic!("expected tool result");
        };
        assert_eq!(
            content,
            vec![the_loop_types::ToolResultPart::Text {
                text: "recent content".into()
            }]
        );

        // The spilled artifact resolves.
        let full = store
            .read_tool_output("s", "tool-outputs/call_1.txt")
            .unwrap()
            .unwrap();
        assert_eq!(full, "42 matches in src/");
    }
}
