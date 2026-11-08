//! `read_file(path, offset?, limit?)` — line-numbered output; records the
//! content hash in the file-read ledger (spec §5.5).

use async_trait::async_trait;

use crate::state::FileReadLedger;
use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

#[derive(Debug, Clone)]
pub struct ReadFileTool {
    spec: ToolSpec,
}

impl ReadFileTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "read_file".to_string(),
            description: "Read a file inside the sandbox workspace with 1-based line numbers. Use this to inspect files; use offset/limit to page through large files. Do not use for search — use grep.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "path": {"type": "string", "description": "Workspace-relative file path"},
                    "offset": {"type": "integer", "minimum": 1, "description": "First line to show (default 1)"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Max lines to show (default 2000)"}
                }),
                &["path"],
            ),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: std::time::Duration::from_secs(30),
            max_output_tokens: 10_000,
        };
        Self { spec }
    }
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ReadFileTool {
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
        let offset = args["offset"].as_u64().unwrap_or(1).max(1);
        let limit = args["limit"].as_u64().unwrap_or(2000).clamp(1, 2000);

        let bytes = ctx
            .sandbox_backend
            .read_file(&ctx.sandbox, path)
            .await
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;

        // Stale-read guard: remember what the model has seen.
        ctx.file_reads.record(path, &FileReadLedger::digest(&bytes));

        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len() as u64;
        let start = offset.saturating_sub(1) as usize;
        let shown: Vec<String> = lines
            .iter()
            .skip(start)
            .take(limit as usize)
            .enumerate()
            .map(|(i, l)| format!("{:>6}|{}", start as u64 + i as u64 + 1, l))
            .collect();
        let mut out = shown.join("\n");
        if out.is_empty() {
            out = format!("{path} is empty (0 lines)");
        } else if (start as u64 + limit) < total {
            out.push_str(&format!(
                "\n… ({total} lines total; {} more — use offset to page)",
                total - (start as u64 + limit)
            ));
        }
        Ok(ToolOutput::new(out))
    }
}
