//! `write_file(path, content)` — new files / full rewrites only; existing
//! files must have been read first (stale-read guard, spec §5.5).

use async_trait::async_trait;

use crate::state::FileReadLedger;
use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

#[derive(Debug, Clone)]
pub struct WriteFileTool {
    spec: ToolSpec,
}

impl WriteFileTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "write_file".to_string(),
            description: "Write a file in the sandbox workspace, creating parent directories. Use for NEW files or full rewrites; for targeted changes to an existing file use edit_file. Existing files must be read first.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "path": {"type": "string", "description": "Workspace-relative file path"},
                    "content": {"type": "string", "description": "Full file content"}
                }),
                &["path", "content"],
            ),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            kind: ToolKind::Local,
            timeout: std::time::Duration::from_secs(60),
            max_output_tokens: 2_000,
        };
        Self { spec }
    }
}

impl Default for WriteFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WriteFileTool {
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
        let content = args["content"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`content` (string) is required".into()))?;

        // Stale-read guard for overwrites (phase-02 plan rule 8).
        if let Ok(existing) = ctx.sandbox_backend.read_file(&ctx.sandbox, path).await {
            let current_hash = FileReadLedger::digest(&existing);
            match ctx.file_reads.hash(path) {
                None => {
                    return Err(ToolError::Recoverable(format!(
                        "{path} already exists and has not been read in this session. Read it first (stale-read guard), then write."
                    )));
                }
                Some(h) if h != current_hash => {
                    return Err(ToolError::Recoverable(format!(
                        "{path} changed on disk since you last read it. Re-read it, then retry the write."
                    )));
                }
                Some(_) => {}
            }
        }

        ctx.sandbox_backend
            .write_file(&ctx.sandbox, path, content.as_bytes())
            .await
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;
        Ok(ToolOutput::new(format!(
            "wrote {} bytes to {path}",
            content.len()
        )))
    }
}
