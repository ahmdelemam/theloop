//! Subagent wire types (phase-04 plan): everything that crosses the durable
//! `Worker` RPC boundary — the handoff the parent sends, the report the child
//! returns, and the budget/policy/workspace primitives both sides share.
//!
//! Plain serde data only (this crate has no IO dependencies). The harness
//! converts [`crate::PermissionPolicySnapshot`] to/from its rule engine; the
//! Restate worker serializes these through `Json<...>`.

use serde::{Deserialize, Serialize};

use crate::events::SubagentStatus;
use crate::message::Usage;
use crate::session::SandboxHandleWire;

/// How the child's sandbox relates to the parent's (phase-04 plan §workspace).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    /// Explore agent: parent's sandbox, write tools removed from the registry.
    SharedReadOnly,
    /// Implement agent (sequential): parent's sandbox, edits visible to both.
    #[default]
    Shared,
    /// Parallel writers (Phase 6): fresh sandbox, merged back by the parent.
    /// Scaffolded here; the Worker creates/destroys it, merge lands later.
    Isolated,
}

/// A pointer to a child-produced artifact the parent may read (phase-04 plan).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub path: String,
    pub description: String,
}

/// The budget slice the parent grants the child (phase-04 plan §types):
/// turns/tokens/cost remaining at spawn time, derived from the parent's
/// [`crate::LoopStateHeader`] usage and limits. The child's effective
/// [`Limits`] are capped by this — never the parent's full budget.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Budget {
    pub turns: u32,
    pub max_total_tokens: u64,
    pub max_cost_usd: f64,
}

/// Serde-safe snapshot of a [`PermissionPolicy`] (the harness type cannot
/// live here — `the-loop-types` is dependency-free). Rule strings round-trip
/// through the harness's `Rule::parse` on the child side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PermissionPolicySnapshot {
    /// Permission mode name (`"default"`, `"read_only"`, ...).
    pub mode: String,
    /// `tool` / `tool(pattern)` rule strings, evaluated deny-first.
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
}

/// Everything the child needs to run its bounded loop (phase-04 plan §types).
///
/// The context firewall lives here: the child receives `context_summary` —
/// a condensed goal+progress slice — never the parent's raw tool logs. The
/// parent's sandbox handle rides along because the `Worker` is a plain
/// service (no K/V state) and cannot look the parent's state up itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentHandoff {
    /// Parent session id (shared-sandbox attach key).
    pub parent_session_id: String,
    /// Fresh uuid for THIS invocation (journaled source, deterministic).
    pub subagent_id: String,
    /// Agent type from `config/agents.yaml` (`explore` | `implement` | ...).
    pub agent_type: String,
    /// The delegated prompt, verbatim.
    pub task: String,
    /// Condensed parent state (goal + progress summary — see §context firewall).
    pub context_summary: String,
    /// Parent artifacts the child may reference (v1: empty).
    pub artifacts: Vec<ArtifactRef>,
    /// Parent depth + 1. `Worker::execute` rejects `depth > max_spawn_depth`.
    pub depth: u32,
    /// Budget slice granted to the child; child usage is deducted from the
    /// parent on return.
    pub budget_remaining: Budget,
    /// Parent policy snapshot; child effective policy = agent YAML ∩ this
    /// (deny wins — a child never gains permissions).
    pub parent_policy: PermissionPolicySnapshot,
    /// Parent session's sandbox (Shared*/Isolated attach decision).
    pub parent_sandbox: SandboxHandleWire,
    /// Workspace mode resolved from the agent definition.
    pub workspace: WorkspaceMode,
    /// Host path of an isolated git worktree (phase 6). `None` keeps the
    /// worker's default sandbox workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
}

/// What the child sends back (phase-04 plan §types). Failed/Incomplete are
/// VALUES here — the `Worker` only errors on auth/config problems, so the
/// parent always sees a tool result and its loop continues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentReport {
    pub subagent_id: String,
    pub agent_type: String,
    pub status: SubagentStatus,
    /// Capped at the agent's `report_max_tokens` (default 2000).
    pub summary: String,
    pub artifacts: Vec<ArtifactRef>,
    /// Workspace-relative paths the child wrote (parent review shortcut).
    pub files_changed: Vec<String>,
    /// Child's cumulative LLM usage — deducted from the parent budget.
    pub usage: Usage,
    /// Terminal detail for `Failed` (loop errors, refusals, ...).
    pub error: Option<String>,
}

impl SubagentReport {
    /// A failed step report that keeps the wave going (phase 6): the parent
    /// retries this id and preserves every sibling result.
    pub fn failed(step_id: &str, agent_type: &str, err: impl std::fmt::Display) -> Self {
        let detail = err.to_string();
        Self {
            subagent_id: step_id.to_string(),
            agent_type: agent_type.to_string(),
            status: SubagentStatus::Failed,
            summary: format!("step `{step_id}` failed: {detail}"),
            artifacts: Vec::new(),
            files_changed: Vec::new(),
            usage: Usage::default(),
            error: Some(detail),
        }
    }

    /// Render as the parent's `spawn_subagent` tool result text
    /// (phase-04 plan §spawn_subagent: "status: ...\nfiles_changed: ...").
    pub fn render_tool_result(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("status: {}\n", self.status));
        if !self.files_changed.is_empty() {
            out.push_str(&format!(
                "files_changed: [{}]\n",
                self.files_changed.join(", ")
            ));
        }
        if let Some(err) = &self.error {
            out.push_str(&format!("error: {err}\n"));
        }
        out.push('\n');
        out.push_str(self.summary.trim());
        if !self.artifacts.is_empty() {
            out.push_str("\n\nartifacts:");
            for a in &self.artifacts {
                out.push_str(&format!("\n- {} ({})", a.path, a.description));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::SubagentStatus;

    #[test]
    fn handoff_report_serde_roundtrip() {
        let handoff = SubagentHandoff {
            parent_session_id: "sess-1".into(),
            subagent_id: "child-9".into(),
            agent_type: "explore".into(),
            task: "find the bug".into(),
            context_summary: "goal: fix #12".into(),
            artifacts: vec![ArtifactRef {
                path: "tool-outputs/t1.txt".into(),
                description: "spill".into(),
            }],
            depth: 1,
            budget_remaining: Budget {
                turns: 12,
                max_total_tokens: 40_000,
                max_cost_usd: 1.5,
            },
            parent_policy: PermissionPolicySnapshot {
                mode: "default".into(),
                deny: vec!["shell(rm*)".into()],
                ask: vec![],
                allow: vec!["shell(cargo test*)".into()],
            },
            parent_sandbox: SandboxHandleWire {
                backend: "local_fs".into(),
                id: "sess-1".into(),
                name: "sess-1".into(),
                session_id: "sess-1".into(),
                agent_id: Some("main".into()),
                workspace: "/tmp/ws".into(),
            },
            workspace: WorkspaceMode::SharedReadOnly,
            workspace_path: None,
        };
        let report = SubagentReport {
            subagent_id: "child-9".into(),
            agent_type: "explore".into(),
            status: SubagentStatus::Success,
            summary: "the bug is in main.rs".into(),
            artifacts: vec![],
            files_changed: vec![],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 3,
                ..Default::default()
            },
            error: None,
        };

        let hj = serde_json::to_string(&handoff).unwrap();
        let back: SubagentHandoff = serde_json::from_str(&hj).unwrap();
        assert_eq!(back, handoff);

        let rj = serde_json::to_string(&report).unwrap();
        let back: SubagentReport = serde_json::from_str(&rj).unwrap();
        assert_eq!(back, report);
        assert_eq!(back.status, SubagentStatus::Success);
    }

    #[test]
    fn workspace_mode_serde_tags() {
        assert_eq!(
            serde_json::to_string(&WorkspaceMode::SharedReadOnly).unwrap(),
            "\"shared_read_only\""
        );
        assert_eq!(
            serde_json::to_string(&WorkspaceMode::Isolated).unwrap(),
            "\"isolated\""
        );
        let m: WorkspaceMode = serde_json::from_str("\"shared\"").unwrap();
        assert_eq!(m, WorkspaceMode::Shared);
    }

    #[test]
    fn report_renders_tool_result_text() {
        let report = SubagentReport {
            subagent_id: "c".into(),
            agent_type: "implement".into(),
            status: SubagentStatus::Failed,
            summary: "could not build".into(),
            artifacts: vec![],
            files_changed: vec!["src/a.rs".into()],
            usage: Usage::default(),
            error: Some("model refused".into()),
        };
        let text = report.render_tool_result();
        assert!(text.starts_with("status: failed"));
        assert!(text.contains("files_changed: [src/a.rs]"));
        assert!(text.contains("error: model refused"));
        assert!(text.contains("could not build"));
    }
}
