//! `glob_search(pattern, path?)` — filename search inside the sandbox,
//! sorted by mtime descending, capped (spec §5.5).
//!
//! Docker: GNU `find` with `-printf` (the debian sandbox image guarantees GNU
//! find). local_fs: host walk. The backend branch is contained here because
//! BSD find (macOS host) lacks `-printf`.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use globset::{Glob, GlobMatcher};

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};
use the_loop_sandbox::ExecSpec;

/// Cap on collected candidates before sorting.
const MAX_CANDIDATES: usize = 5_000;

#[derive(Debug, Clone)]
pub struct GlobSearchTool {
    spec: ToolSpec,
}

impl GlobSearchTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "glob_search".to_string(),
            description: "Find files by glob pattern (e.g. `src/**/*.rs`), newest first. Use for locating files; use grep to search inside them. Do not use `shell find` instead.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "pattern": {"type": "string", "description": "Glob pattern, e.g. src/**/*.rs"},
                    "path": {"type": "string", "description": "Directory to search (default workspace root)"}
                }),
                &["pattern"],
            ),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(60),
            max_output_tokens: 6_000,
        };
        Self { spec }
    }
}

impl Default for GlobSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

fn match_any(matchers: &[GlobMatcher], path: &str) -> bool {
    matchers.iter().any(|m| m.is_match(path))
}

#[async_trait]
impl Tool for GlobSearchTool {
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
        let matchers: Vec<GlobMatcher> = ["".to_string(), pattern.to_string()]
            .iter()
            .map(|p| Glob::new(p))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ToolError::Recoverable(format!("invalid glob pattern: {e}")))?
            .into_iter()
            .map(|g| g.compile_matcher())
            .collect();

        // (mtime_secs, path) candidates.
        let mut found: Vec<(i64, String)> = Vec::new();
        match ctx.sandbox_backend.id() {
            "local_fs" => {
                let workspace = std::path::Path::new(&ctx.sandbox.workspace);
                let root = the_loop_sandbox::resolve_host(workspace, base)
                    .map_err(|e| ToolError::Recoverable(e.to_string()))?;
                if !root.is_dir() {
                    return Err(ToolError::Recoverable(format!("{base} is not a directory")));
                }
                for entry in walkdir::WalkDir::new(&root)
                    .follow_links(false)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_file())
                    .take(MAX_CANDIDATES)
                {
                    let rel = entry.path().strip_prefix(workspace).unwrap_or(entry.path());
                    let rel_str = rel.to_string_lossy();
                    if match_any(&matchers, &rel_str) {
                        let mtime = std::fs::metadata(entry.path())
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        found.push((mtime, rel_str.to_string()));
                    }
                }
            }
            _ => {
                let dir = the_loop_sandbox::confine_lexical("/workspace", base)
                    .map_err(|e| ToolError::Recoverable(e.to_string()))?;
                let cmd = format!(
                    "cd {} && find . -type f -printf '%T@ %p\\n' 2>/dev/null | sort -rn | head -n {MAX_CANDIDATES}",
                    shell_single_quote(&dir)
                );
                let res = ctx
                    .sandbox_backend
                    .exec(
                        &ctx.sandbox,
                        ExecSpec::shell(cmd).with_timeout(Duration::from_secs(55)),
                    )
                    .await
                    .map_err(|e| ToolError::Infra(e.to_string()))?;
                for line in String::from_utf8_lossy(&res.stdout).lines() {
                    if let Some((mtime, path)) = line.split_once(' ') {
                        let path = path.trim_start_matches("./");
                        if match_any(&matchers, path) {
                            found.push((
                                mtime.split('.').next().unwrap_or("0").parse().unwrap_or(0),
                                path.to_string(),
                            ));
                        }
                    }
                }
            }
        }

        // Dedupe (BTreeMap), sort by mtime desc.
        let mut unique: BTreeMap<(i64, String), ()> = BTreeMap::new();
        for f in found {
            unique.insert(f, ());
        }
        let mut sorted: Vec<(i64, String)> = unique.into_iter().map(|(k, ())| k).collect();
        sorted.sort_by(|a, b| b.cmp(a));

        const CAP: usize = 200;
        let total = sorted.len();
        let mut out: Vec<String> = sorted.iter().take(CAP).map(|(_, p)| p.clone()).collect();
        if total > CAP {
            out.push(format!(
                "… {total} matches total; showing {CAP} (refine the pattern to narrow down)"
            ));
        } else if total == 0 {
            out.push(format!("no files match {pattern}"));
        }
        Ok(ToolOutput::new(out.join("\n")))
    }
}

/// Single-quote a string for POSIX sh (phase-02 plan shell-quoting rule).
pub(crate) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
