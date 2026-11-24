//! the-loop-types: canonical, provider-neutral types shared by every crate.
//!
//! Home of the canonical message model (Message, ContentBlock), events,
//! session state, budget/cost types, and the model registry types.
//! No dependencies on IO crates — everything else depends on this, never the reverse.

pub mod events;
pub mod message;
pub mod planning;
pub mod session;
pub mod subagent;

pub use events::{AgentEvent, RiskLevel, SubagentStatus, TaskStatus};
pub use message::{
    ContentBlock, ImageSource, Message, ModelResponse, Role, StopReason, ToolResultPart, Usage,
};
pub use planning::{
    CheckResult, JudgeRequest, JudgeVerdict, PlanRequest, PlanStep, SessionMode, TaskPlan,
    execution_order, validate_plan,
};
pub use session::{
    ApprovalResolution, EVENT_RING_CAP, EventRing, LoopStateHeader, PendingApprovalWire, RingEntry,
    RunOverrides, SandboxHandleWire, SendResponse, StatusResponse, TaskBudget, TodoWire,
    TurnSummary, UserMessage,
};
pub use subagent::{
    ArtifactRef, Budget, PermissionPolicySnapshot, SubagentHandoff, SubagentReport, WorkspaceMode,
};

/// Placeholder removed as phases land. See `plans/` for the type layout.
pub fn placeholder() {}
