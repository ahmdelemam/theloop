//! `git_diff(path?)` — read-only sandbox `git diff` (phase-05 plan §Judge):
//! the Judge inspects WHAT CHANGED, never just the worker's summary.
//!
//! Requirement: `git` must exist where the command runs — inside the sandbox
//! image for the `docker` backend, on the host for `local_fs` (documented in
//! the phase-05 PR notes). A missing `git`/non-repo workspace surfaces as a
//! normal result (stderr + exit code) or an infra error the loop shows to
//! the model; it never fails silently.

use std::time::Duration;

use async_trait::async_trait;

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};
use the_loop_sandbox::ExecSpec;

#[derive(Debug, Clone)]
pub struct GitDiffTool {
    spec: ToolSpec,
}

impl GitDiffTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "git_diff".to_string(),
            description: "Show uncommitted changes in the sandbox workspace (git diff). Use this to review what workers changed. Requires a git repository in the workspace.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "path": {"type": "string", "description": "Limit the diff to this path (default: whole workspace)"},
                    "stat": {"type": "boolean", "description": "Show only the diffstat summary instead of full diffs"}
                }),
                &[],
            ),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(120),
            max_output_tokens: 10_000,
        };
        Self { spec }
    }
}

impl Default for GitDiffTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for GitDiffTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let path = args["path"].as_str().map(|s| s.to_string());
        let stat = args["stat"].as_bool().unwrap_or(false);

        let res = match ctx.sandbox_backend.id() {
            "docker" => {
                // Git runs inside the container against /workspace (the
                // sandbox image must ship git — documented requirement).
                let scope = path
                    .map(|p| format!(" -- {}", shell_single_quote(&p)))
                    .unwrap_or_default();
                let stat_flag = if stat { " --stat" } else { "" };
                ctx.sandbox_backend
                    .exec(
                        &ctx.sandbox,
                        ExecSpec::shell(format!(
                            "cd /workspace && git diff{stat_flag}{scope} 2>&1 | head -n 2000"
                        ))
                        .with_timeout(Duration::from_secs(115)),
                    )
                    .await
            }
            _ => {
                // local_fs: run host `git` against the workspace directory.
                let mut cmd = vec![
                    "git".to_string(),
                    "-C".to_string(),
                    ctx.sandbox.workspace.clone(),
                ];
                cmd.push("diff".to_string());
                if stat {
                    cmd.push("--stat".to_string());
                }
                cmd.push("--".to_string());
                if let Some(p) = &path {
                    cmd.push(p.clone());
                }
                ctx.sandbox_backend
                    .exec(
                        &ctx.sandbox,
                        ExecSpec::new(cmd).with_timeout(Duration::from_secs(115)),
                    )
                    .await
            }
        }
        .map_err(|e| match e {
            the_loop_sandbox::SandboxError::Timeout(_) => {
                ToolError::Recoverable("git diff timed out".into())
            }
            other => ToolError::Infra(format!(
                "git diff failed to run (is `git` available in the sandbox?): {other}"
            )),
        })?;

        // Non-zero exits (not a repository, bad path, ...) are normal
        // results — the Judge sees them and adapts, like the shell tool.
        let combined = String::from_utf8_lossy(&res.combined_output()).to_string();
        let mut out = format!("exit code: {}\n", res.exit_code);
        if combined.trim().is_empty() {
            out.push_str("(no changes)");
        } else {
            out.push_str(&combined);
        }
        Ok(ToolOutput::new(out))
    }
}

/// Single-quote for `sh -c` (mirrors the grep/glob_search helpers).
pub(crate) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::spec::ToolContext;
    use std::sync::Arc;
    use the_loop_sandbox::{LocalFsSandboxBackend, SandboxBackend, SandboxHandle};

    fn tool_ctx(workspace: &std::path::Path, session: &str) -> ToolContext {
        let backend: Arc<dyn SandboxBackend> = Arc::new(LocalFsSandboxBackend::new(
            workspace.parent().unwrap().to_path_buf(),
        ));
        let handle: SandboxHandle = the_loop_types::SandboxHandleWire {
            backend: "local_fs".into(),
            id: session.into(),
            name: session.into(),
            session_id: session.into(),
            agent_id: Some("main".into()),
            workspace: workspace.display().to_string(),
        }
        .into();
        ToolContext {
            session_id: session.into(),
            agent_id: "main".into(),
            sandbox: handle,
            sandbox_backend: backend,
            artifacts: Arc::new(crate::artifacts::FsArtifactStore::new(
                workspace.parent().unwrap().join("artifacts"),
            )),
            file_reads: Default::default(),
            todos: Default::default(),
            skills: Arc::new(crate::tools::SkillsIndex::default()),
        }
    }

    fn run_git(args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .args(args)
            .output()
            .expect("git available on the host for these tests")
    }

    #[test]
    fn spec_is_read_only_with_judge_friendly_schema() {
        let tool = GitDiffTool::new();
        assert_eq!(tool.spec().name, "git_diff");
        assert!(tool.spec().annotations.read_only);
        assert!(!tool.spec().annotations.destructive);
        assert_eq!(tool.spec().kind, ToolKind::Local);
    }

    #[tokio::test]
    async fn shows_uncommitted_changes_in_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&["init", "-q", repo.to_str().unwrap()]);
        run_git(&["-C", repo.to_str().unwrap(), "config", "user.email", "t@t"]);
        run_git(&["-C", repo.to_str().unwrap(), "config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "before\n").unwrap();
        run_git(&["-C", repo.to_str().unwrap(), "add", "a.txt"]);
        run_git(&["-C", repo.to_str().unwrap(), "commit", "-qm", "init"]);
        std::fs::write(repo.join("a.txt"), "after\n").unwrap();

        let ctx = tool_ctx(&repo, "gittest");
        let tool = GitDiffTool::new();
        let out = tool.execute(&ctx, serde_json::json!({})).await.unwrap();
        assert!(
            out.text.contains("+after"),
            "diff must show the change: {}",
            out.text
        );
        assert!(out.text.contains("-before"), "{}", out.text);

        // Scoped to a path with no changes → "(no changes)".
        let out = tool
            .execute(&ctx, serde_json::json!({"path": "missing.rs"}))
            .await
            .unwrap();
        assert!(out.text.contains("(no changes)"), "{}", out.text);
    }

    #[tokio::test]
    async fn non_repo_workspace_is_a_normal_result() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ctx = tool_ctx(&ws, "gittest-norepo");
        let out = GitDiffTool::new()
            .execute(&ctx, serde_json::json!({}))
            .await
            .unwrap();
        // git exits 128/129 on a non-repository; the tool reports it as text.
        assert!(
            out.text.contains("exit code: 128")
                || out.text.contains("exit code: 129")
                || out.text.to_lowercase().contains("not a git repository"),
            "non-repo must be a normal, visible result: {}",
            out.text
        );
    }
}
