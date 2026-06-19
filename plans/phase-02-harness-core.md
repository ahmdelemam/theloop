# Phase 2 — Harness Core (`the-loop-harness` + `the-loop-sandbox`)

**Depends on:** [Phase 1](phase-01-llm-providers.md)  
**Blocks:** Phase 3+  
**Estimated effort:** 6–8 days

> **Design context:** [architecture-extensibility.md](architecture-extensibility.md) — `LlmProvider` + `SandboxBackend` traits

## Goals

Implement the **agent harness runtime** without Restate — the same layer Claude Code implements in `query.ts` and Cursor implements in its agent loop. Must be fully unit-testable with in-memory session state.

Introduce **`the-loop-sandbox`** with pluggable backends: **Docker default**, **local filesystem** for unit tests.

## Acceptance criteria

- [ ] `QueryLoop` runs multi-turn ReAct loop with `MockLlmProvider` (trait, not concrete client)
- [ ] `SandboxBackend` trait with `DockerSandboxBackend` (default) + `LocalFsSandboxBackend` (tests)
- [ ] `shell`, `read_file`, `write_file` tools use `SandboxBackend` — not host filesystem
- [ ] `ToolRegistry` dispatches: `read_file`, `write_file`, `glob_search`, `grep`, `shell`
- [ ] `ContextPipeline` runs stages 1–3 (budget, microcompact, scratchpad flush)
- [ ] `PermissionPolicy` blocks denied tools before execution
- [ ] `HookRegistry` fires `pre_tool_use` / `post_tool_use`
- [ ] `cargo test -p the-loop-harness` passes without Restate or network

---

## Research summary

### What is a harness loop?

Industry definition (2026): **Agent = Model + Harness**. The harness implements:

1. **Turn loop** — call LLM → parse tool calls → execute → append results → repeat
2. **Tool orchestration** — permission check → hooks → execute → summarize
3. **Context engineering** — what enters the window each turn

Claude Code `query.ts` responsibilities (from architecture analysis):
- Assemble system prompt + attachments
- Run compaction pipeline before API call
- Stream/parse model response
- Dispatch tool use through permission + hook chain
- Manage turn state, token budget, termination

OpenAI Agents SDK equivalent: `Runner.run()` with tools, guardrails, and handoffs.

Reference: [Agentic Harness Engineering — 10 components](https://www.innobu.com/en/agentic-harness-engineering.html)

### ReAct loop algorithm

```
while turn < max_turns && !done:
  messages = context_pipeline.prepare(session)
  response = llm.chat(messages, tools=registry.schemas())
  if response.has_tool_calls():
    for call in response.tool_calls:
      if !permissions.allow(call): return Err(Denied)
      hooks.pre_tool_use(&call)
      result = registry.execute(call).await
      hooks.post_tool_use(&call, &result)
      messages.push(tool_result(call.id, result))
  else:
    done = true
    final_answer = response.content
```

**Why max_turns:** Guardrail against infinite loops (Vercel reported 80% tool reduction from harness discipline).

### Tool design rule

"Ten focused tools beat fifty overlapping ones" — start with 4 file tools; expand in Phase 4/7.

| Tool | Claude equivalent | Cursor equivalent |
|------|-------------------|-------------------|
| `read_file` | Read | read_file |
| `write_file` | Write/Edit | write |
| `glob_search` | Glob | file search |
| `grep` | Grep | codebase_search |
| `shell` | Bash tool | terminal — **runs inside sandbox** |

---

## Sandbox backends (why pluggable)

| Backend | When | Why |
|---------|------|-----|
| **`DockerSandboxBackend`** | Default local + k3d worker with docker.sock | Real isolation; matches OpenAI Agents SDK container sandbox pattern |
| **`LocalFsSandboxBackend`** | `cargo test`, CI without Docker | Fast; path traversal checks still apply |
| **`KubernetesJobSandboxBackend`** | v2 / prod overlay | No docker.sock in pod; sandbox as K8s Job — see [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) |

Config: `config/sandbox.yaml` — `backend: docker | local_fs`.

**Why Docker default:** `shell` on host is unsafe; container enforces network isolation (`network: isolated`) and resource limits.

### `bollard` crate

**Why bollard:** Official Docker HTTP API client in Rust; async; no shelling out to `docker` CLI (easier to test and secure).

```toml
# the-loop-sandbox
bollard = "0.18"
```

---

## Crate design

### Dependencies

| Crate | Why |
|-------|-----|
| `the-loop-llm` | `Arc<dyn LlmProvider>` |
| `the-loop-sandbox` | `Arc<dyn SandboxBackend>` |
| `the-loop-types` | `SessionState`, `ToolResult` |
| `async-trait` | `Tool` trait async methods |
| `tokio` | Async runtime |
| `walkdir` + `glob` | File search |
| `regex` or `grep-regex` | Content search |
| `tracing` | Spans per turn/tool |

### Module layout

```
crates/the-loop-harness/
└── src/
    ├── lib.rs
    ├── query_loop.rs      # Main ReAct loop
    ├── session.rs         # In-memory SessionState (replaced by Restate in P3)
    ├── tools/
    │   ├── mod.rs
    │   ├── registry.rs    # ToolRegistry
    │   ├── trait.rs       # Tool trait
    │   ├── read_file.rs
    │   ├── write_file.rs
    │   ├── glob_search.rs
    │   └── grep.rs
    ├── context/
    │   ├── mod.rs
    │   └── pipeline.rs    # ContextPipeline stages
    ├── permissions.rs     # PermissionPolicy
    └── hooks.rs             # HookRegistry
```

### `Tool` trait

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn schema(&self) -> ToolDefinition;  // OpenAI function schema
    async fn execute(&self, ctx: &ToolContext, args: serde_json::Value) -> Result<ToolResult, ToolError>;
}

pub struct ToolContext {
    pub session_id: String,
    pub sandbox: SandboxHandle,   // active container or local_fs root
    pub agent_id: String,
    pub sandbox_backend: Arc<dyn SandboxBackend>,
}
```

### `QueryLoop` struct

```rust
pub struct QueryLoop {
    pub llm: Arc<dyn LlmProvider>,
    pub registry: Arc<ToolRegistry>,
    pub sandbox_backend: Arc<dyn SandboxBackend>,
    pub permissions: Arc<PermissionPolicy>,
    pub hooks: Arc<HookRegistry>,
    pub context_pipeline: ContextPipeline,
    pub config: QueryLoopConfig,
}

pub struct QueryLoopConfig {
    pub max_turns: u32,           // default 50
    pub model: String,
    pub system_prompt: String,
}
```

### Session sandbox lifecycle

```rust
// At session start (QueryLoop or Restate handler):
let handle = sandbox_backend
    .create(SandboxCreateOptions {
        session_id: session_id.clone(),
        image: config.sandbox.docker.image.clone(),
        ..
    })
    .await?;

// At session end:
sandbox_backend.destroy(&handle).await?;
```

**Why explicit create/destroy:** Docker containers must be cleaned up; GitOps env may enforce pod lifecycle limits.

`LocalFsSandboxBackend` maps `create` → `artifacts/{session_id}/workspace/` on host.

---

## Context pipeline (stages 1–3 in Phase 2)

Full 6-stage pipeline completed in Phase 6. Phase 2 implements:

### Stage 1: Budget check

```rust
pub struct TokenBudget {
    pub max_context: usize,      // e.g. 180_000
    pub reserve_output: usize,   // e.g. 8_000
}

fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    // Heuristic: chars / 4 (refine with tiktoken later)
}
```

If over budget → trigger stage 2.

### Stage 2: Microcompact

Replace tool results older than N turns with one-line summaries:
```
[tool:grep result truncated — 42 matches in src/]
```

**Why:** Claude Code microcompact reduces noise without LLM call.

### Stage 3: Scratchpad flush

Write full history slice to `{artifacts_dir}/{session_id}/scratchpad.md`.
Inject scratchpad **summary** (last 2K chars) into system message.

**Why:** Anthropic recommends scratchpad files (`claude-progress.txt`) for long-task recovery.

---

## Permission model

```rust
pub struct PermissionPolicy {
    allow: HashSet<String>,
    deny: HashSet<String>,
}

impl PermissionPolicy {
    pub fn check(&self, tool_name: &str) -> Result<(), PermissionDenied> {
        if self.deny.contains(tool_name) { return Err(...) }
        if !self.allow.is_empty() && !self.allow.contains(tool_name) { return Err(...) }
        Ok(())
    }
}
```

**Default for main agent:** allow all built-ins except nothing denied.

**Deny by default in Phase 4** for subagent YAML configs.

Maps to Claude Code permission modes and Cursor approval categories.

---

## Hooks

```rust
pub trait HarnessHooks: Send + Sync {
    fn pre_tool_use(&self, call: &ToolCall) -> Result<(), HookBlocked>;
    fn post_tool_use(&self, call: &ToolCall, result: &ToolResult);
    fn on_turn_start(&self, turn: u32);
    fn on_turn_end(&self, turn: u32);
}

pub struct NoopHooks;  // default for tests
```

Phase 8 adds OTel span creation in hook implementations.

Claude Code has 27 hook event types; we start with 4, extend as needed.

---

## Tests

| Test | Description |
|------|-------------|
| `query_loop_single_turn_answer` | Mock LLM returns text, no tools |
| `query_loop_tool_round_trip` | Mock LLM calls read_file → result fed back |
| `permission_denies_shell` | Tool blocked before execute |
| `docker_sandbox_exec` | Integration test — requires Docker |
| `local_fs_blocks_traversal` | `../../etc/passwd` rejected |
| `microcompact_truncates_old_tools` | Old tool outputs shortened |
| `hook_blocks_on_pre` | pre_tool_use returns Err |

### Mock LLM pattern

```rust
struct MockLlm {
    responses: VecDeque<ChatResponse>,
}
// Implement LlmBackend trait for test injection
```

**Why trait abstraction:** `QueryLoop` accepts `dyn LlmProvider` + `dyn SandboxBackend` in tests; production uses config factory.

---

## Integration point for Phase 3

`QueryLoop::run(&mut SessionState) -> Result<RunOutcome, HarnessError>` — stateless aside from `SessionState` mutations. Phase 3 wraps each LLM/tool call in `ctx.run()` and persists `SessionState` to Restate K/V after each turn.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Token estimate inaccurate | Conservative threshold; LLM summarize in Phase 6 |
| grep on large repos slow | `head_limit`, timeout per tool |

## Next phase

→ [phase-03-restate-session.md](phase-03-restate-session.md)
