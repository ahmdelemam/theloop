//! One MCP tool. A hang becomes an error so the loop keeps running.

use std::sync::Arc;

use rmcp::RoleClient;
use rmcp::service::Peer;
use tokio::sync::Mutex;

use crate::mcp::call::call_tool;
use crate::tools::output::maybe_spill;
use crate::tools::spec::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

pub struct McpTool {
    spec: ToolSpec,
    remote_name: String,
    client: Arc<Mutex<Peer<RoleClient>>>,
}

impl McpTool {
    pub fn new(spec: ToolSpec, remote_name: String, client: Arc<Mutex<Peer<RoleClient>>>) -> Self {
        Self {
            spec,
            remote_name,
            client,
        }
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let client = self.client.lock().await;
        let (text, is_error) = call_tool(&client, &self.remote_name, args, self.spec.timeout)
            .await
            .map_err(|e| {
                if e.starts_with("timed out") {
                    ToolError::Recoverable(e)
                } else {
                    ToolError::Infra(e)
                }
            })?;
        drop(client);
        if is_error {
            return Err(ToolError::Recoverable(text));
        }
        let (shown, _) = maybe_spill(
            ctx.artifacts.as_ref(),
            &ctx.session_id,
            &self.spec.name,
            &text,
            self.spec.max_output_tokens,
        )
        .map_err(|e| ToolError::Infra(e.to_string()))?;
        Ok(ToolOutput::new(shown))
    }
}
