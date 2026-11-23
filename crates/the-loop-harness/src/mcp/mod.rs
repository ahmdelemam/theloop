//! MCP clients (phase 7). Stdio servers are spawned with an explicit env
//! allowlist. Tool names are `mcp__{server}__{tool}`, capped at 64 characters.

mod call;
mod client;
mod config;
mod names;
mod search;
mod tool;

pub use client::McpManager;
pub use config::{McpConfig, McpServerConfig};
pub use names::{mcp_tool_name, tool_name_matches};
pub use search::{DeferredTools, SearchTools};

use std::sync::Arc;

use crate::tools::spec::Tool;

/// Tools discovered from MCP, ready to merge into a [`crate::tools::ToolRegistry`].
#[derive(Clone)]
pub struct McpRegistration {
    pub tools: Vec<Arc<dyn Tool>>,
    pub defer_threshold: usize,
    /// Appended to the system prompt when tools are deferred.
    pub prompt_note: String,
}
