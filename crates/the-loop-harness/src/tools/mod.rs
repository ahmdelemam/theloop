//! Built-in tools (spec §5.5): read_file, edit_file, write_file,
//! glob_search, grep, shell, write_todos, load_skill.

pub mod edit_file;
pub mod escalate_to_plan;
pub mod git_diff;
pub mod glob_search;
pub mod grep;
pub mod memory;
pub mod output;
pub mod read_file;
pub mod registry;
pub mod request_approval;
pub mod shell;
pub mod skills;
pub mod spawn_subagent;
pub mod spec;
pub mod todos;
pub mod write_file;

pub use registry::ToolRegistry;
pub use skills::{SkillEntry, SkillsIndex};
pub use spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolResult, ToolSpec,
    ToolUse,
};
