# Phase 7 — MCP Tool Integration (`rmcp`)

**Depends on:** [Phase 2](phase-02-harness-core.md) (ToolRegistry)  
**Blocks:** none  
**Estimated effort:** 3–4 days

## Goals

Integrate **Model Context Protocol (MCP)** — industry standard for agent-to-tool connectivity (Claude native, Cursor, OpenAI SDK, DR agent templates).

## Acceptance criteria

- [ ] MCP servers configured in `config/mcp.yaml`
- [ ] At startup, harness connects to each server and registers tools as `mcp_{server}_{tool}`
- [ ] Subagent YAML can allowlist specific MCP tools
- [ ] MCP tool calls wrapped in `ctx.run()` when inside Restate handlers
- [ ] Graceful shutdown disconnects MCP clients

---

## Research summary

### MCP in 2026 agent stacks

| Product | MCP role |
|---------|----------|
| Claude Code | Native deepest integration; `assembleToolPool()` merges built-in + MCP |
| Cursor | MCP + proprietary tools; Jira, Datadog, etc. |
| OpenAI Agents SDK | Built-in MCP server tool calling |
| DataRobot agents | MCP servers in agent template |

Protocols:
- **MCP** — vertical: agent → tools/data ([spec](https://modelcontextprotocol.io))
- **A2A** — horizontal: agent → agent (deferred; we use Restate RPC)

Reference: [Multi-agent guide 2026](https://aiworkflowlab.dev/article/building-multi-agent-ai-systems-2026-architecture-patterns-mcp-production-orchestration)

### Official Rust SDK: `rmcp`

- Repo: [modelcontextprotocol/rust-sdk](https://github.com/modelcontextprotocol/rust-sdk)
- Crate: [`rmcp` on crates.io](https://crates.io/crates/rmcp) (v1.7.0+)
- **3.5k+ GitHub stars**, actively maintained (2026)

```toml
rmcp = { version = "1.7", features = [
    "client",
    "transport-child-process",      # stdio MCP servers
    "transport-streamable-http-client-reqwest",  # remote HTTP MCP
    "schemars",
] }
```

### Transport options

| Transport | Use case | rmcp feature |
|-----------|----------|--------------|
| stdio | Local MCP server subprocess (`npx`, `uvx`) | `transport-child-process` |
| Streamable HTTP | Remote MCP (Slack, hosted) | `transport-streamable-http-client-reqwest` |

Example stdio client (from rmcp docs):

```rust
use rmcp::{ServiceExt, transport::{ConfigureCommandExt, TokioChildProcess}};
use tokio::process::Command;

let service = ()
    .serve(TokioChildProcess::new(Command::new("uvx").configure(|cmd| {
        cmd.arg("mcp-server-git");
    }))?)
    .await?;

let tools = service.list_tools(Default::default()).await?;
```

---

## Configuration (`config/mcp.yaml`)

```yaml
servers:
  git:
    transport: stdio
    command: uvx
    args: ["mcp-server-git"]
    env: {}
    tools_allow: null  # null = all tools from server

  slack:
    transport: http
    url: https://mcp.example.com/slack
    headers:
      Authorization: "Bearer ${SLACK_MCP_TOKEN}"
    tools_allow: [post_message, list_channels]

  atlassian:
    transport: stdio
    command: npx
    args: ["-y", "@atlassian/mcp-server"]
    tools_allow: [search_jira, get_confluence_page]
```

**Why explicit `tools_allow`:** Principle of least privilege — don't expose entire MCP surface to every agent.

---

## `McpToolRegistry` extension

```rust
pub struct McpManager {
    clients: HashMap<String, RunningMcpClient>,
}

impl McpManager {
    pub async fn connect_all(config: &McpConfig) -> Result<Self, McpError>;
    pub fn register_tools(&self, registry: &mut ToolRegistry, allow: Option<&HashSet<String>>);
    pub async fn shutdown(self);
}

pub struct McpTool {
    server_name: String,
    tool_name: String,
    client: Arc<McpClientHandle>,
    schema: ToolDefinition,
}

#[async_trait]
impl Tool for McpTool {
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.client.call_tool(&self.tool_name, args).await
    }
}
```

### Tool naming

Prefix: `mcp_{server}_{tool}` e.g. `mcp_git_git_status`

**Why prefix:** Avoid collisions with built-in tools; clear origin in logs.

---

## Restate durability wrapper

```rust
// In Restate handler, not inside McpTool directly:
let result = ctx
    .run(|| mcp_manager.call_tool("git", "git_status", args))
    .await?;
```

`McpTool::execute` used only in Phase 2 in-memory tests; production path goes through durable wrapper.

---

## Subagent MCP access

```yaml
agents:
  explore:
    tools:
      allow: [read_file, grep, mcp_git_git_status]
      # NO mcp_slack_post_message
```

Parent agent may have broader MCP allowlist than explore subagent.

---

## Lifecycle

```
the-loop serve:
  1. Load mcp.yaml
  2. McpManager::connect_all (parallel with timeout 30s per server)
  3. Register tools into ToolRegistry
  4. Start Restate HttpServer
  5. on shutdown signal: McpManager::shutdown
```

Failed MCP server at startup: **warn and continue** if `optional: true`; **fail** if required.

---

## Security

- MCP servers run as subprocess — same UID as worker; document risk in `docs/DECISIONS.md`
- Never pass `DATAROBOT_API_KEY` to MCP env
- OAuth MCP (`rmcp` feature `auth`) for remote servers — Phase 7.1

---

## Tests

| Test | Description |
|------|-------------|
| `mcp_git_list_tools` | Integration with real uvx (ignored in CI) |
| `mcp_mock_stdio` | Fake MCP server script returns fixed tools |
| `tool_name_prefix` | Registration naming |
| `allowlist_filters_tools` | Only allowed MCP tools registered |

---

## Risks

| Risk | Mitigation |
|------|------------|
| MCP server crash mid-session | `ctx.run` retries; reconnect on TerminalError |
| Tool schema drift | Refresh tools on each `serve` startup |
| rmcp API changes | Pin version; follow [migration guide](https://github.com/modelcontextprotocol/rust-sdk/discussions/716) |

## Next phase

→ [phase-08-production.md](phase-08-production.md)
