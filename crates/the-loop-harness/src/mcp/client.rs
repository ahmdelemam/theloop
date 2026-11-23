//! Connect stdio MCP servers and expose their tools as harness [`Tool`]s.
//! HTTP entries are parsed; this build connects stdio (the verified path).

use std::sync::Arc;
use std::time::Duration;

use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::error::HarnessError;
use crate::mcp::McpRegistration;
use crate::mcp::call::{allowed, map_annotations};
use crate::mcp::config::{McpConfig, McpServerConfig, McpTransport, expand_env};
use crate::mcp::names::mcp_tool_name;
use crate::mcp::tool::McpTool;
use crate::tools::spec::{Tool, ToolKind, ToolSpec};

pub struct McpManager {
    registration: McpRegistration,
    clients: Vec<RunningService<RoleClient, ()>>,
}

impl McpManager {
    pub async fn connect_all(config: &McpConfig) -> Result<Self, HarnessError> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut clients = Vec::new();
        let mut names = config.servers.keys().cloned().collect::<Vec<_>>();
        names.sort();
        for name in names {
            let server = &config.servers[&name];
            match connect_one(&name, server).await {
                Ok((client, found)) => {
                    tools.extend(found);
                    clients.push(client);
                }
                Err(err) if server.optional => {
                    tracing::warn!("mcp server `{name}` skipped: {err}");
                }
                Err(err) => return Err(err),
            }
        }
        let prompt_note = if tools.len() > config.defer_threshold {
            format!(
                "MCP tools ({}) are deferred. Call search_tools with a query to enable matches for the rest of the session.",
                tools.len()
            )
        } else {
            String::new()
        };
        Ok(Self {
            registration: McpRegistration {
                tools,
                defer_threshold: config.defer_threshold,
                prompt_note,
            },
            clients,
        })
    }

    pub fn registration(&self) -> &McpRegistration {
        &self.registration
    }

    pub async fn shutdown(self) {
        for client in self.clients {
            let _ = client.cancel().await;
        }
    }
}

async fn connect_one(
    server: &str,
    cfg: &McpServerConfig,
) -> Result<(RunningService<RoleClient, ()>, Vec<Arc<dyn Tool>>), HarnessError> {
    let McpTransport::Stdio { command, args, env } = &cfg.transport else {
        return Err(HarnessError::Config(format!(
            "mcp server `{server}` uses HTTP; this build connects stdio servers"
        )));
    };
    if command.is_empty() {
        return Err(HarnessError::Config(format!(
            "mcp server `{server}` has an empty command"
        )));
    }
    let mut cmd = Command::new(command);
    cmd.args(args).env_clear().kill_on_drop(true);
    for (key, value) in env {
        cmd.env(key, expand_env(value));
    }
    let transport = TokioChildProcess::new(cmd)
        .map_err(|e| HarnessError::Config(format!("mcp `{server}` spawn: {e}")))?;
    let client = tokio::time::timeout(Duration::from_secs(30), ().serve(transport))
        .await
        .map_err(|_| HarnessError::Config(format!("mcp `{server}` connect timed out")))?
        .map_err(|e| HarnessError::Config(format!("mcp `{server}` handshake: {e}")))?;

    let listed = client
        .list_all_tools()
        .await
        .map_err(|e| HarnessError::Config(format!("mcp `{server}` tools/list: {e}")))?;

    let shared = Arc::new(Mutex::new(client.clone()));
    let mut tools = Vec::new();
    for tool in listed {
        let raw_name = tool.name.to_string();
        if !allowed(&raw_name, &cfg.tools_allow) {
            continue;
        }
        let schema = serde_json::to_value(&tool.input_schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
        let spec = ToolSpec {
            name: mcp_tool_name(server, &raw_name),
            description: tool
                .description
                .as_ref()
                .map(|d| d.to_string())
                .unwrap_or_else(|| format!("MCP tool {raw_name} from {server}")),
            input_schema: schema,
            annotations: map_annotations(tool.annotations.as_ref()),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            max_output_tokens: 8_000,
        };
        tools.push(Arc::new(McpTool::new(spec, raw_name, shared.clone())) as Arc<dyn Tool>);
    }
    Ok((client, tools))
}
