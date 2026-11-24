//! the-loop-harness: the agent loop — `QueryLoop`, tools, permissions,
//! context management, hooks (phase-02 plan, agent-loop-spec).
//!
//! Never depends on Restate: the loop is driven against the [`AgentRuntime`]
//! trait, with [`InMemoryRuntime`] for tests today and `RestateRuntime`
//! (Phase 3) tomorrow — one loop, two runtimes (spec §7).

pub mod agents;
pub mod artifacts;
pub mod config;
pub mod context;
pub mod error;
pub mod events;
pub mod hooks;
pub mod limits;
pub mod mcp;
pub mod permissions;
pub mod plan_exec;
pub mod query_loop;
pub mod runtime;
pub mod state;
pub mod telemetry;
pub mod tools;
pub mod worktree;

pub use agents::{AgentConfig, AgentDefinition, SpawnToolConfig};
pub use artifacts::{ArtifactStore, FsArtifactStore, cleanup_artifacts};
pub use config::{AgentProfile, HarnessConfig, SandboxLaunchConfig};
pub use context::{ContextHandoff, ContextPipeline, TokenBudget, apply_handoff};
pub use error::HarnessError;
pub use events::EventBuffer;
pub use hooks::{Hook, HookRegistry, PreToolDecision, StopDecision};
pub use limits::{Limits, StopTrigger, admit_session, budget_slice, limits_for_state};
pub use mcp::{McpConfig, McpManager, McpRegistration};
pub use permissions::{Decision, PermissionMode, PermissionPolicy, Rule};
pub use plan_exec::{DagError, chunk_steps, execute_wave_calls, topological_waves, workspace_for};
pub use query_loop::{FinalAnswer, QueryLoop, RunOutcome, WrapUp};
pub use runtime::{
    AgentRuntime, ApprovalDecision, ApprovalRequest, ApprovalResolver, InMemoryRuntime,
    SubagentHandoff, SubagentReport,
};
pub use state::{DoomLoopDetector, DoomVerdict, FileReadLedger, LoopState, TodoItem, TodosCell};
pub use telemetry::{Metrics, chat_attributes, global_metrics, observe_chat, observe_tool};
pub use tools::{
    SkillEntry, SkillsIndex, Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput,
    ToolRegistry, ToolResult, ToolSpec, ToolUse,
};
pub use worktree::{
    MergeStatus, add_worktree, commit_worktree, ensure_base_commit, merge_branch, repair_step,
};
