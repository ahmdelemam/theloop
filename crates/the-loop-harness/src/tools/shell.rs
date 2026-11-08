//! `shell(command, timeout?, workdir?)` — runs INSIDE the sandbox, never on
//! the host (spec §5.5). Combined stdout/stderr + exit code; a non-zero exit
//! is a normal result, not `is_error`.

use std::time::Duration;

use async_trait::async_trait;

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};
use the_loop_sandbox::ExecSpec;

#[derive(Debug, Clone)]
pub struct ShellTool {
    spec: ToolSpec,
    /// Cap on caller-requested timeout.
    max_timeout: Duration,
}

impl ShellTool {
    pub fn new() -> Self {
        let max_timeout = Duration::from_secs(300);
        let spec = ToolSpec {
            name: "shell".to_string(),
            description: "Run a shell command inside the sandbox container (debian, non-root, no network by default). Combined stdout/stderr + exit code are returned; a non-zero exit code is a normal result. Prefer dedicated tools (read_file, edit_file, grep) over shell for their jobs. The command is the security boundary's subject — never paste secrets.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "command": {"type": "string", "description": "Shell command to run"},
                    "timeout": {"type": "integer", "minimum": 1, "maximum": 300, "description": "Seconds before the call is killed (default 120)"},
                    "workdir": {"type": "string", "description": "Working directory inside the workspace (default workspace root)"}
                }),
                &["command"],
            ),
            annotations: ToolAnnotations::destructive(),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(120),
            max_output_tokens: 10_000,
        };
        Self { spec, max_timeout }
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let command = args["command"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("`command` (string) is required".into()))?;
        let timeout = args["timeout"]
            .as_u64()
            .map(|s| Duration::from_secs(s).min(self.max_timeout))
            .unwrap_or(self.spec.timeout);
        let workdir = args["workdir"].as_str().map(|s| s.to_string());

        let res = ctx
            .sandbox_backend
            .exec(
                &ctx.sandbox,
                ExecSpec::shell(command)
                    .with_timeout(timeout)
                    .with_workdir(workdir.clone().unwrap_or_else(|| ".".to_string())),
            )
            .await
            .map_err(|e| match e {
                the_loop_sandbox::SandboxError::Timeout(_) => {
                    ToolError::Recoverable(format!("timed out after {}s", timeout.as_secs()))
                }
                other => ToolError::Infra(other.to_string()),
            })?;

        let combined_bytes = res.combined_output();
        let combined = String::from_utf8_lossy(&combined_bytes);
        let mut out = format!("exit code: {}\n", res.exit_code);
        if !combined.trim().is_empty() {
            out.push_str(&combined);
        }
        Ok(ToolOutput::new(out))
    }
}
