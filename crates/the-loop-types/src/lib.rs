//! the-loop-types: canonical, provider-neutral types shared by every crate.
//!
//! Home of the canonical message model (Message, ContentBlock), events,
//! session state, budget/cost types, and the model registry types.
//! No dependencies on IO crates — everything else depends on this, never the reverse.

pub mod events;
pub mod message;

pub use events::{AgentEvent, RiskLevel, SubagentStatus, TaskStatus};
pub use message::{
    ContentBlock, ImageSource, Message, ModelResponse, Role, StopReason, ToolResultPart, Usage,
};

/// Placeholder removed as phases land. See `plans/` for the type layout.
pub fn placeholder() {}
