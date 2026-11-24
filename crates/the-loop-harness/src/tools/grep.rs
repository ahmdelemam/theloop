//! `grep(pattern, path?, glob?, output_mode?)` — content search with
//! ripgrep-style semantics, output `path:line:text` (spec §5.5).
//!
//! Docker: GNU `grep -rn` in the container (the debian sandbox image
//! guarantees GNU grep). local_fs: Rust-side search over walked files so the
//! host's BSD grep limitations don't leak in.

use std::time::Duration;

use async_trait::async_trait;
use regex::bytes::Regex as BytesRegex;

use crate::tools::glob_search::shell_single_quote;
use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};
use the_loop_sandbox::ExecSpec;

#[derive(Debug, Clone)]
pub struct GrepTool {
    spec: ToolSpec,
}

impl GrepTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "grep".to_string(),
            description: "Search file contents with a regex, returning path:line:text matches. Use this instead of `shell rg`/`grep` for search. Large outputs are truncated automatically.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "pattern": {"type": "string", "description": "Regular expression"},
                    "path": {"type": "string", "description": "File or directory to search (default workspace root)"},
                    "glob": {"type": "string", "description": "Only search files matching this glob, e.g. *.rs"},
                    "output_mode": {"type": "string", "enum": ["content", "count"], "description": "content (default) or per-file match counts"}
                }),
                &["pattern"],
            ),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(120),
            max_output_tokens: 10_000,
        };
        Self { spec }
    }
}

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`pattern` (string) is required".into()))?;
        let base = args["path"].as_str().unwrap_or(".");
        let glob = args["glob"].as_str();
        let output_mode = args["output_mode"].as_str().unwrap_or("content");
        // Validate the regex up front so the error is actionable.
        let _ = BytesRegex::new(pattern)
            .map_err(|e| ToolError::Recoverable(format!("invalid regex: {e}")))?;

        match ctx.sandbox_backend.id() {
            "local_fs" => self.local_grep(ctx, pattern, base, glob, output_mode).await,
            _ => {
                self.docker_grep(ctx, pattern, base, glob, output_mode)
                    .await
            }
        }
    }
}

impl GrepTool {
    async fn docker_grep(
        &self,
        ctx: &ToolContext,
        pattern: &str,
        base: &str,
        glob: Option<&str>,
        output_mode: &str,
    ) -> Result<ToolOutput, ToolError> {
        let target = the_loop_sandbox::confine_lexical("/workspace", base)
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;
        let include = glob
            .map(|g| format!(" --include={}", shell_single_quote(g)))
            .unwrap_or_default();
        let count_flag = if output_mode == "count" { " -c" } else { "" };
        let cmd = format!(
            "grep -rn{count_flag}{include} -E {} {} 2>/dev/null | head -n 2000",
            shell_single_quote(pattern),
            shell_single_quote(&target)
        );
        let res = ctx
            .sandbox_backend
            .exec(
                &ctx.sandbox,
                ExecSpec::shell(cmd).with_timeout(Duration::from_secs(115)),
            )
            .await
            .map_err(|e| ToolError::Infra(e.to_string()))?;
        // exit code 1 = "no matches" — a normal result.
        let mut out = String::from_utf8_lossy(&res.stdout).to_string();
        if res.exit_code != 0 && res.exit_code != 1 {
            return Err(ToolError::Infra(format!(
                "grep failed with exit code {}: {}",
                res.exit_code,
                String::from_utf8_lossy(&res.stderr)
            )));
        }
        if out.trim().is_empty() {
            out = format!("no matches for {pattern}");
        }
        Ok(ToolOutput::new(out))
    }

    async fn local_grep(
        &self,
        ctx: &ToolContext,
        pattern: &str,
        base: &str,
        glob: Option<&str>,
        output_mode: &str,
    ) -> Result<ToolOutput, ToolError> {
        let re = BytesRegex::new(pattern)
            .map_err(|e| ToolError::Recoverable(format!("invalid regex: {e}")))?;
        let glob_matcher = glob
            .map(|g| {
                globset::Glob::new(g)
                    .map(|g| g.compile_matcher())
                    .map_err(|e| ToolError::Recoverable(format!("invalid glob: {e}")))
            })
            .transpose()?;

        let workspace = std::path::Path::new(&ctx.sandbox.workspace);
        let root = the_loop_sandbox::resolve_host(workspace, base)
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;
        let mut out_lines: Vec<String> = Vec::new();
        const MAX_LINES: usize = 2_000;
        const MAX_FILE: u64 = 1 << 20; // skip >1MB files
        let mut files: Vec<std::path::PathBuf> = if root.is_file() {
            vec![root.clone()]
        } else {
            walkdir::WalkDir::new(&root)
                .follow_links(false)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.path().to_path_buf())
                .collect()
        };
        files.sort(); // deterministic order
        'outer: for file in files {
            let rel = file.strip_prefix(workspace).unwrap_or(&file);
            if let Some(m) = &glob_matcher {
                if !m.is_match(rel.to_string_lossy().as_ref()) {
                    continue;
                }
            }
            let meta = match std::fs::metadata(&file) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.len() > MAX_FILE {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            let rel_str = rel.to_string_lossy();
            if output_mode == "count" {
                let count = re.find_iter(&bytes).count();
                if count > 0 {
                    out_lines.push(format!("{rel_str}:{count}"));
                    if out_lines.len() >= MAX_LINES {
                        break;
                    }
                }
                continue;
            }
            for (line_no, line) in bytes.split(|b| *b == b'\n').enumerate() {
                if re.is_match(line) {
                    let text = String::from_utf8_lossy(line);
                    let truncated: String = text.chars().take(500).collect();
                    out_lines.push(format!("{rel_str}:{}:{truncated}", line_no + 1));
                    if out_lines.len() >= MAX_LINES {
                        break 'outer;
                    }
                }
            }
        }
        let mut out = out_lines.join("\n");
        if out.is_empty() {
            out = format!("no matches for {pattern}");
        }
        Ok(ToolOutput::new(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::spec::ToolContext;
    use std::sync::Arc;
    use the_loop_sandbox::{LocalFsSandboxBackend, SandboxBackend};

    fn tool_ctx(workspace: &std::path::Path) -> ToolContext {
        let backend: Arc<dyn SandboxBackend> =
            Arc::new(LocalFsSandboxBackend::new(workspace.to_path_buf()));
        let handle = the_loop_types::SandboxHandleWire {
            backend: "local_fs".into(),
            id: "s".into(),
            name: "s".into(),
            session_id: "s".into(),
            agent_id: Some("main".into()),
            workspace: workspace.display().to_string(),
        }
        .into();
        ToolContext {
            session_id: "s".into(),
            agent_id: "main".into(),
            sandbox: handle,
            sandbox_backend: backend,
            artifacts: Arc::new(crate::artifacts::FsArtifactStore::new(
                workspace.join("artifacts"),
            )),
            file_reads: Default::default(),
            todos: Default::default(),
            skills: Arc::new(crate::tools::SkillsIndex::default()),
        }
    }

    #[tokio::test]
    async fn local_grep_rejects_paths_outside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("note.txt"), b"alpha token").unwrap();
        std::fs::write(tmp.path().join("secret.txt"), b"alpha outside").unwrap();
        let ctx = tool_ctx(&workspace);
        let tool = GrepTool::new();

        let inside = tool
            .execute(&ctx, serde_json::json!({"pattern": "alpha", "path": "."}))
            .await
            .unwrap();
        assert!(inside.text.contains("note.txt"), "{}", inside.text);
        assert!(!inside.text.contains("secret.txt"), "{}", inside.text);

        let escaped = tool
            .execute(
                &ctx,
                serde_json::json!({"pattern": "alpha", "path": "../secret.txt"}),
            )
            .await;
        assert!(escaped.is_err(), "dotdot must not be searched");

        let absolute = tool
            .execute(
                &ctx,
                serde_json::json!({"pattern": "alpha", "path": "/etc/passwd"}),
            )
            .await;
        assert!(
            absolute.is_err(),
            "absolute paths outside the workspace must fail"
        );
    }
}
