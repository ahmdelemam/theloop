//! Output truncation & spill (spec §5.4): results over the token cap are
//! written to `artifacts/{session}/tool-outputs/{tool_use_id}.txt` and
//! replaced by head + tail + a one-line pointer.

use crate::artifacts::ArtifactStore;
use crate::error::HarnessError;
use crate::tools::spec::ToolResult;

/// Rough chars-per-token estimate used across the context pipeline (spec §6.2).
pub const CHARS_PER_TOKEN: usize = 4;

/// Spill a tool result if it exceeds `max_output_tokens` (chars/4). Returns
/// the (possibly truncated) text and the artifact path when spilled.
pub fn maybe_spill(
    artifacts: &dyn ArtifactStore,
    session_id: &str,
    tool_use_id: &str,
    text: &str,
    max_output_tokens: usize,
) -> Result<(String, Option<String>), HarnessError> {
    let cap = max_output_tokens.max(1) * CHARS_PER_TOKEN;
    if text.len() <= cap {
        return Ok((text.to_string(), None));
    }
    let artifact = artifacts.write_tool_output(session_id, tool_use_id, text)?;
    let head: String = text.chars().take(500).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(500)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let stub = format!(
        "{head}\n[truncated: {} chars total; full output: {artifact} — use read_file with offset to page through it]\n{tail}",
        text.len()
    );
    Ok((stub, Some(artifact)))
}

/// Apply spill to a tool result in place (error results stay as-is: they are
/// short by construction and must remain fully visible).
pub fn spill_result(
    artifacts: &dyn ArtifactStore,
    session_id: &str,
    result: &mut ToolResult,
    max_output_tokens: usize,
) -> Result<(), HarnessError> {
    if result.is_error {
        return Ok(());
    }
    let text = result.text();
    let (new_text, _) = maybe_spill(
        artifacts,
        session_id,
        &result.tool_use_id,
        &text,
        max_output_tokens,
    )?;
    if new_text != text {
        let replaced = crate::tools::spec::ToolResult::ok(&result.tool_use_id, new_text);
        result.content = replaced.content;
    }
    Ok(())
}

/// One-line clearing stub for microcompaction (phase-02 stage 2).
pub fn clearing_stub(tool_name: &str, artifact_path: &str) -> String {
    format!("[cleared: {tool_name}; full output: {artifact_path}]")
}
