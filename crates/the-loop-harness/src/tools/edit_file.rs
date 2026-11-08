//! `edit_file(path, old_string, new_string, replace_all?)` — exact string
//! replacement, the primary edit tool (spec §5.5). Fails with an actionable
//! message when the match is non-unique or the model's view is stale.

use async_trait::async_trait;

use crate::state::FileReadLedger;
use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

#[derive(Debug, Clone)]
pub struct EditFileTool {
    spec: ToolSpec,
}

impl EditFileTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "edit_file".to_string(),
            description: "Edit a file by exact string replacement: old_string must match exactly once (or set replace_all). Use this for targeted changes — never rewrite whole files for small edits. Read the file first.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "path": {"type": "string", "description": "Workspace-relative file path"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
                }),
                &["path", "old_string", "new_string"],
            ),
            annotations: ToolAnnotations::write(),
            kind: ToolKind::Local,
            timeout: std::time::Duration::from_secs(60),
            max_output_tokens: 2_000,
        };
        Self { spec }
    }
}

impl Default for EditFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`path` (string) is required".into()))?;
        let old_string = args["old_string"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`old_string` (string) is required".into()))?;
        let new_string = args["new_string"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`new_string` (string) is required".into()))?;
        let replace_all = args["replace_all"].as_bool().unwrap_or(false);
        if old_string.is_empty() {
            return Err(ToolError::Recoverable(
                "old_string must not be empty".into(),
            ));
        }

        let current = ctx
            .sandbox_backend
            .read_file(&ctx.sandbox, path)
            .await
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;

        // Stale-read guard (phase-02 plan rule 8).
        let current_hash = FileReadLedger::digest(&current);
        match ctx.file_reads.hash(path) {
            None => {
                return Err(ToolError::Recoverable(format!(
                    "{path} has not been read in this session. Read it before editing (stale-read guard)."
                )));
            }
            Some(h) if h != current_hash => {
                return Err(ToolError::Recoverable(format!(
                    "{path} changed on disk since you last read it. Re-read it, then retry the edit."
                )));
            }
            Some(_) => {}
        }

        let content = String::from_utf8_lossy(&current);
        let occurrences = content.match_indices(old_string).count();
        if occurrences == 0 {
            // Idempotent replay (spec §8): an edit that already landed fails
            // safely — treat "new_string already present" as success.
            if !new_string.is_empty() && content.contains(new_string) {
                return Ok(ToolOutput::new(format!(
                    "edit to {path} already applied (new_string present)"
                )));
            }
            return Err(ToolError::Recoverable(format!(
                "old_string not found in {path}. The file may have changed — re-read it and retry."
            )));
        }
        if occurrences > 1 && !replace_all {
            return Err(ToolError::Recoverable(format!(
                "old_string matches {occurrences} times in {path}. Add more context to make it unique, or set replace_all."
            )));
        }

        let new_content = if replace_all {
            content.replacen(old_string, new_string, usize::MAX)
        } else {
            content.replacen(old_string, new_string, 1)
        };
        ctx.sandbox_backend
            .write_file(&ctx.sandbox, path, new_content.as_bytes())
            .await
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;
        Ok(ToolOutput::new(format!(
            "edited {path}: replaced {occurrences} occurrence(s)"
        )))
    }
}
