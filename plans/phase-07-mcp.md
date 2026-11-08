# Phase 7 — MCP Tool Integration (`rmcp`)

**Depends on:** [Phase 2](phase-02-harness-core.md) (ToolRegistry)  
**Blocks:** none  
**Estimated effort:** 3–4 days

## Goals

Integrate **Model Context Protocol (MCP)** — industry standard for agent-to-tool connectivity (Claude native, Cursor, OpenAI SDK, agent templates).

## Acceptance criteria

- [ ] MCP servers configured in `config/mcp.yaml`
- [ ] At startup, harness connects to each server and registers tools as `mcp__{server}__{tool}` (≤ 64 chars)
- [ ] MCP tool **annotations** (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) mapped to `ToolAnnotations` — default to the *unsafe* value when absent
- [ ] `structuredContent` / `outputSchema` results rendered as JSON text; large results spilled like built-ins
- [ ] Subagent YAML can allowlist specific MCP tools (glob patterns, e.g. `mcp__git__*`)
- [ ] MCP tool calls go through the runtime (`ctx.run`) with per-call timeout
- [ ] Deferred tool loading (`search_tools`) when MCP tool count exceeds threshold
- [ ] Graceful shutdown disconnects MCP clients

---

## Research summary

### MCP in 2026 agent stacks

| Product | MCP role |
|---------|----------|
| Claude Code | Native deepest integration; `assembleToolPool()` merges built-in + MCP |
| Cursor | MCP + proprietary tools; Jira, Datadog, etc. |
| OpenAI Agents SDK | Built-in MCP server tool calling |
| the-loop (target) | MCP tools via `rmcp` — Phase 7 |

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

Prefix: `mcp__{server}__{tool}` e.g. `mcp__git__git_status`

**Why prefix:** Avoid collisions with built-in tools; clear origin in logs. **Why double underscore:** server and tool names often contain `_`; `__` keeps the name parseable back to `(server, tool)` and matches Claude Code's convention. Names longer than 64 chars (provider limit) are truncated with a short hash suffix and mapped back via a lookup table.

---

## Annotations, results, and trust

| MCP field | Harness mapping | Default if missing |
|-----------|-----------------|--------------------|
| `readOnlyHint` | `annotations.read_only` (parallel batch eligible) | `false` |
| `destructiveHint` | `annotations.destructive` (approval in Default mode) | `true` |
| `idempotentHint` | `annotations.idempotent` (replay rules) | `false` |
| `openWorldHint` | `annotations.open_world` (lethal-trifecta rule) | `true` |
| `outputSchema` + `structuredContent` | JSON text in `ToolResult` | text content |
| `isError: true` | `ToolResult.is_error = true` | — |

**Why unsafe defaults:** annotations are hints from a third party; absence must not grant parallelism or skip approval. Operators can override per tool in `mcp.yaml` (`annotations_override`).

MCP output is **untrusted** (spec §13): it only ever appears inside `ToolResult`, is size-capped/spilled, and an `open_world` MCP tool following untrusted input requires approval when private data is in scope.

**Elicitation** (server asks the user for input mid-call) maps onto the Phase 9 approval/awakeable flow; until Phase 9, decline elicitation requests.

---

## Deferred tool loading (`search_tools`)

Large MCP servers expose dozens of tools; sending every schema every turn costs thousands of prefix tokens and degrades tool selection.

- If total MCP tools for an agent > `mcp.defer_threshold` (default 20), register only a built-in `search_tools(query)` tool plus each server's one-line description in the system prompt.
- `search_tools` returns matching tool names + schemas; selected tools are added to the **tail** of the tool list for the rest of the session (one deliberate cache break), never removed mid-session.

**Why:** matches the 2026 pattern (Anthropic tool search, Cursor dynamic MCP tools) — progressive disclosure for tools, like skills.

---

## Change notifications

Handle `notifications/tools/list_changed`: refresh the server's tool list for **new** sessions; running sessions keep their frozen tool set (prompt cache + replay determinism).

---

## Restate durability wrapper

`McpTool` is a normal `ToolKind::Local` tool, so `RestateRuntime::run_local_tool` wraps it in a named `ctx.run` like any built-in — no MCP-specific durability code. Remote side effects (e.g. `post_message`) are at-least-once: prefer servers/tools that accept an idempotency key, and pass `{session_id}:{tool_use_id}` when the tool schema allows it.

---

## Subagent MCP access

```yaml
agents:
  explore:
    tools:
      allow: [read_file, grep, mcp__git__git_status]
      # NO mcp__slack__post_message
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

- MCP stdio servers run as subprocess — same UID as worker; document risk in `docs/DECISIONS.md` (ADR-008). Prefer running stdio servers that touch the workspace **inside the session sandbox** (`docker exec` transport) so they see only the sandboxed files.
- Env passed to MCP servers is an explicit allowlist per server — never inherit the worker env (`COMMANDCODE_API_KEY`, DB URLs)
- Pin server versions (`uvx mcp-server-git==x.y`, `npx -y pkg@x.y`) — unpinned `npx -y` executes whatever is latest
- OAuth 2.1 for remote servers (`rmcp` feature `auth`, MCP authorization spec) — Phase 7.1
- Log every MCP call (server, tool, duration, is_error) as an OTel span

---

## Tests

| Test | Description |
|------|-------------|
| `mcp_git_list_tools` | Integration with real uvx (ignored in CI) |
| `mcp_mock_stdio` | Fake MCP server script returns fixed tools |
| `tool_name_prefix` | Registration naming, 64-char truncation round-trip |
| `allowlist_filters_tools` | Only allowed MCP tools registered |
| `annotations_default_unsafe` | Missing hints → destructive + open_world |
| `deferred_loading_threshold` | > 20 tools → only `search_tools` exposed |
| `mcp_call_timeout` | Hanging server → error result, loop continues |

---

## Risks

| Risk | Mitigation |
|------|------------|
| MCP server crash mid-session | `ctx.run` retries; reconnect on TerminalError |
| Tool schema drift | Refresh tools on each `serve` startup |
| rmcp API changes | Pin version; follow [migration guide](https://github.com/modelcontextprotocol/rust-sdk/discussions/716) |

## Next phase

→ [phase-08-production.md](phase-08-production.md)
