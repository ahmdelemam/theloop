# Phase 2 — Harness Core (`the-loop-harness` + `the-loop-sandbox`)

**Depends on:** [Phase 1](phase-01-llm-providers.md)  
**Blocks:** Phase 3+  
**Estimated effort:** 8–10 days

> **Design context:** [architecture-extensibility.md](architecture-extensibility.md) — `LlmProvider` + `SandboxBackend` traits  
> **Normative contract:** [agent-loop-spec.md](agent-loop-spec.md) — turn algorithm, stop conditions, tool pipeline, context layout. This phase implements it against `InMemoryRuntime`.

## Goals

Implement the **agent harness runtime** without Restate — the same layer Claude Code implements in `query.ts` and Cursor implements in its agent loop. Must be fully unit-testable with in-memory session state.

Introduce **`the-loop-sandbox`** with pluggable backends: **Docker default**, **local filesystem** for unit tests.

## Acceptance criteria

- [ ] `QueryLoop::drive<R: AgentRuntime>` implements the spec loop; `InMemoryRuntime` used in tests (Phase 3 adds `RestateRuntime` — **no second loop implementation**)
- [ ] `SandboxBackend` trait with `DockerSandboxBackend` (default) + `LocalFsSandboxBackend` (tests)
- [ ] `shell`, `read_file`, `edit_file`, `write_file` tools use `SandboxBackend` — not host filesystem
- [ ] `ToolRegistry` dispatches: `read_file`, `edit_file`, `write_file`, `glob_search`, `grep`, `shell`, `write_todos`, `load_skill`
- [ ] Tools declare `ToolSpec` + annotations (read_only / destructive / idempotent / open_world); read-only calls in one turn run in parallel
- [ ] Args validated against JSON Schema; denials, schema errors, timeouts returned to the model as `is_error` results (loop continues)
- [ ] Large outputs spilled to `artifacts/{session}/tool-outputs/` (spec §5.4)
- [ ] `ContextPipeline`: provider-usage-based budget, tool-result clearing, scratchpad flush — **system prompt byte-stable across turns**
- [ ] `PermissionPolicy::decide` returns `Allow | Deny | Ask` with argument-pattern rules
- [ ] `HookRegistry` fires `session_start`, `pre_tool_use` (can block/modify), `post_tool_use`, `pre_compact`, `stop` (can force continue)
- [ ] Stop conditions per spec §4 (wrap-up on budget, doom-loop detection, max_tokens handling)
- [ ] Spec conformance tests (spec §14) pass; `cargo test -p the-loop-harness` passes without Restate or network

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
loop:
  if limits exceeded: wrap_up()  -> Incomplete            # tool-less summary call
  request  = context_pipeline.prepare(state)              # stable prefix + tail reminder
  response = runtime.llm(request)
  append(response.message)
  match response.stop_reason:
    ToolUse  -> results = execute_batch(tool_uses)        # validate -> permission -> hooks -> run
                append(tool_results(results))             # one result per call, original order
    EndTurn  -> if stop_hook says continue: append(msg) else: return Done
    MaxTokens-> continue / retry larger (spec §4)
    Refusal  -> return Failed
  checkpoint(state)
```

Full reference implementation and stop-condition table: [agent-loop-spec.md §3–4](agent-loop-spec.md).

**Why a denied tool is not `return Err(Denied)`:** aborting the run on denial wastes all prior work and gives the model no chance to pick an allowed alternative. Claude Code and the OpenAI Agents SDK return denials as tool results; only terminal errors stop the loop.

**Why max_turns (plus token/cost/time budgets):** Guardrail against runaway loops; on exhaustion we still produce a summary (`Incomplete`) instead of discarding the run.

### Tool design rule

"Ten focused tools beat fifty overlapping ones" — start with the core set; expand in Phase 4/7.

| Tool | Claude equivalent | Cursor equivalent |
|------|-------------------|-------------------|
| `read_file` | Read | read_file |
| `edit_file` | Edit | edit (string replace) |
| `write_file` | Write | write |
| `glob_search` | Glob | file search |
| `grep` | Grep | grep |
| `shell` | Bash tool | terminal — **runs inside sandbox** |
| `write_todos` | TodoWrite | todo list |
| `load_skill` | Skill | skills |

**Why `edit_file` is required in v1:** every leading coding harness edits by exact string replacement (or `apply_patch`), not whole-file rewrites — fewer output tokens, no accidental truncation, and a verifiable failure when the model's view of the file is stale. Contract in [spec §5.5](agent-loop-spec.md).

Tool descriptions are prompts: each states **when to use and when not to** (e.g. "use `grep`, not `shell rg`"), and error messages tell the model how to recover.

---

## Sandbox backends (why pluggable)

| Backend | When | Why |
|---------|------|-----|
| **`DockerSandboxBackend`** | Default local + k3d worker with docker.sock | Real isolation; matches OpenAI Agents SDK container sandbox pattern |
| **`LocalFsSandboxBackend`** | `cargo test`, CI without Docker | Fast; path traversal checks still apply |
| **`KubernetesJobSandboxBackend`** | v2 / prod overlay | No docker.sock in pod; sandbox as K8s Job — see [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) |

Config: `config/sandbox.yaml` — `backend: docker | local_fs`.

**Why Docker default:** `shell` on host is unsafe; container enforces network isolation (`network: isolated`) and resource limits.

Docker backend implementation rules:
- **Deterministic container name** `tl-{session_id}-{agent_id}` and get-or-create semantics — Restate may re-run `create` after a crash ([spec §8](agent-loop-spec.md)).
- Workspace lives in a **named Docker volume** (`tl-ws-{session_id}`), not a host bind mount — bind paths differ between host, worker pod, and k3d node (Phase 10).
- `exec` runs via `bollard` exec API with per-call timeout, `--read-only` root FS + writable `/workspace` and `/tmp`, `--cap-drop=ALL`, `--security-opt no-new-privileges`, non-root user, pids limit.
- `config.allowed_commands` is a UX filter only — the container is the security boundary (`cargo test; curl …` bypasses prefix checks).
- Labels `the-loop.session=<id>` on every container/volume so a reaper (Phase 8) can delete orphans.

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
| `the-loop-types` | Canonical `Message`/`ContentBlock`, `AgentEvent`, `TaskStatus` |
| `async-trait` | `Tool` trait async methods |
| `tokio` | Async runtime |
| `walkdir` + `glob` | File search |
| `regex` or `grep-regex` | Content search |
| `jsonschema` | Validate tool args before execution |
| `globset` | Permission path patterns (`write_file(src/**)`) |
| `serde_yaml` | Skill frontmatter |
| `tracing` | Spans per turn/tool |

### Module layout

```
crates/the-loop-harness/
└── src/
    ├── lib.rs
    ├── query_loop.rs      # QueryLoop::drive (spec §3)
    ├── runtime.rs         # AgentRuntime trait + InMemoryRuntime (spec §7)
    ├── state.rs           # LoopState (messages, usage, todos, file_reads, doom detector)
    ├── limits.rs          # budgets, doom loop, wrap-up (spec §4, §11)
    ├── events.rs          # AgentEvent (spec §10)
    ├── tools/
    │   ├── mod.rs
    │   ├── registry.rs    # ToolRegistry + execute_batch (parallel read-only)
    │   ├── spec.rs        # Tool trait, ToolSpec, ToolAnnotations, ToolKind
    │   ├── output.rs      # truncation + spill
    │   ├── read_file.rs
    │   ├── edit_file.rs
    │   ├── write_file.rs
    │   ├── glob_search.rs
    │   ├── grep.rs
    │   ├── shell.rs
    │   ├── todos.rs
    │   └── skills.rs      # Agent Skills loader + load_skill
    ├── context/
    │   ├── mod.rs
    │   ├── pipeline.rs    # prepare(): prefix + history + tail reminder
    │   ├── budget.rs      # usage-based token accounting
    │   └── compact.rs     # tool-result clearing (P2), LLM compaction (P6)
    ├── permissions.rs     # PermissionPolicy (Allow/Deny/Ask)
    └── hooks.rs           # HookRegistry
```

### `Tool` trait

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;   // name, description, input_schema, annotations, kind, timeout (spec §5.1)
    async fn execute(&self, ctx: &ToolContext, args: serde_json::Value) -> Result<ToolOutput, ToolError>;
}

pub struct ToolContext {
    pub session_id: String,
    pub agent_id: String,
    pub sandbox: SandboxHandle,   // active container or local_fs root
    pub sandbox_backend: Arc<dyn SandboxBackend>,
    pub artifacts: Arc<dyn ArtifactStore>,   // spill target
    pub file_reads: FileReadLedger,          // stale-read guard for edit_file/write_file
}

pub enum ToolError {
    /// Returned to the model as is_error=true (bad path, no match, non-unique old_string)
    Recoverable(String),
    /// Sandbox unreachable etc. — runtime may retry; if exhausted, becomes an error result
    Infra(String),
}
```

**Why `ToolError::Recoverable` vs `Infra`:** logical failures go straight back to the model; only infrastructure failures are worth a durable retry (spec §7 retry table).

### `QueryLoop` struct

```rust
pub struct QueryLoop {
    pub registry: Arc<ToolRegistry>,
    pub permissions: Arc<PermissionPolicy>,
    pub hooks: Arc<HookRegistry>,
    pub context: ContextPipeline,
    pub model_caps: ModelCaps,      // from config/models.yaml (spec §12)
    pub limits: Limits,             // config/harness.yaml (spec §11)
    pub agent: AgentProfile,        // system prompt, model alias, tool allowlist
}

impl QueryLoop {
    pub async fn drive<R: AgentRuntime>(&self, rt: &mut R, st: &mut LoopState)
        -> Result<RunOutcome, HarnessError>;
}

pub enum RunOutcome { Done(FinalAnswer), Incomplete(WrapUp), Failed(String), Cancelled, Yielded }
```

**Why `LlmProvider` is no longer a field:** the runtime owns side effects (`rt.llm(...)`), so the same `drive` is durable under Restate and direct in tests. `InMemoryRuntime` holds the `Arc<dyn LlmProvider>`.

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
    pub context_window: usize,   // from ModelCaps, not hard-coded
    pub reserve_output: usize,   // ModelCaps.max_output_tokens (capped)
}

fn current_tokens(st: &LoopState) -> usize {
    // Provider-reported input of the last call + chars/4 of messages appended since.
    st.last_input_tokens as usize + estimate_chars_div_4(&st.messages[st.last_call_len..])
}
```

**Why provider usage, not a full chars/4 estimate:** the previous response already tells us the exact prompt size; estimating only the delta keeps error small without bundling a tokenizer per model.

Thresholds (fraction of `context_window - reserve_output`): **≥ 60% → stage 2**, **≥ 85% → LLM compaction (Phase 6)**.

### Stage 2: Tool-result clearing (microcompact)

Replace tool results older than the last K turns (default 5) with one-line stubs pointing at the spilled artifact:
```
[cleared: grep → 42 matches in src/; full output: tool-outputs/call_abc.txt]
```

**Why:** Same idea as Claude Code microcompact / Anthropic context editing — old tool output is the bulk of the window and the least valuable. It breaks the prompt cache once; run it in batches (not every turn) so the prefix stays stable between clearings.

### Stage 3: Scratchpad flush + tail reminder

Write notes / progress to `{artifacts_dir}/{session_id}/scratchpad.md`. Put a **pointer and a short excerpt** in the `<system-reminder>` tail block on the newest message — **never in the system prompt** ([spec §6.1](agent-loop-spec.md)).

**Why tail, not system:** the system prompt is the cached prefix; changing it every turn invalidates the cache for the whole request (up to 10× cost on long sessions). Anthropic still recommends scratchpad files (`claude-progress.txt`) for long-task recovery — placement is what changed.

### System prompt assembly (once per session)

```
<base agent prompt from config/prompts/{agent}.md>
<environment: OS, sandbox workdir, git repo yes/no — static for the session>
<AGENTS.md: root + nested, capped>
<skills index: "- name: description" for each SKILL.md>
```

Frozen into `LoopState.system_prompt` at session start; tools sorted by name and serialized once.

---

## Permission model

```rust
pub enum Decision { Allow, Deny(String), Ask(String) }

pub enum PermissionMode {
    Default,        // rules apply; unmatched destructive tools => Ask
    AcceptEdits,    // file edits inside workspace auto-allowed; shell still per rules
    ReadOnly,       // only read_only tools (plan mode)
    Bypass,         // CI/evals in disposable sandboxes only
}

pub struct PermissionPolicy {
    mode: PermissionMode,
    deny: Vec<Rule>,    // evaluated first — deny always wins
    ask: Vec<Rule>,
    allow: Vec<Rule>,
}

/// Rule syntax: `tool` or `tool(pattern)`:
///   shell(git status*)   shell(cargo test*)   write_file(src/**)   mcp__slack__*
pub struct Rule { tool: GlobMatcher, arg: Option<GlobMatcher> }

impl PermissionPolicy {
    pub fn decide(&self, spec: &ToolSpec, input: &Value) -> Decision {
        // 1. deny rules  2. mode (ReadOnly blocks non-read_only)  3. ask rules
        // 4. allow rules  5. fallback: read_only => Allow, else Ask (Default) / Allow (Bypass)
    }
}
```

**Why tri-state + argument patterns:** name-only allow/deny cannot express "allow `cargo test`, ask for anything else in `shell`". `Ask` is the hook into Phase 9 approvals; until Phase 9, `InMemoryRuntime` resolves `Ask` from config (`auto_approve: true|false`).

**Default for main agent:** mode `Default` — read-only tools allowed, edits inside workspace allowed, `shell` asks unless matched by an allow rule.

**Subagents (Phase 4):** effective policy = **intersection** of parent policy and agent YAML allowlist — a child can never gain permissions.

Maps to Claude Code permission modes / rules and Cursor approval categories.

---

## Hooks

```rust
#[async_trait]
pub trait Hook: Send + Sync {
    async fn session_start(&self, _st: &LoopState) -> HookResult<()> { Ok(()) }
    async fn user_prompt_submit(&self, _msg: &mut Message) -> HookResult<()> { Ok(()) }
    async fn pre_tool_use(&self, _call: &ToolUse) -> HookResult<PreToolDecision> { Ok(PreToolDecision::Continue) }
    async fn post_tool_use(&self, _call: &ToolUse, _res: &ToolResult) -> HookResult<()> { Ok(()) }
    async fn pre_compact(&self, _st: &LoopState) -> HookResult<()> { Ok(()) }
    async fn stop(&self, _st: &LoopState) -> HookResult<StopDecision> { Ok(StopDecision::Allow) }
}

pub enum PreToolDecision { Continue, Modify(serde_json::Value), Block(String) }
pub enum StopDecision { Allow, Continue(String) }   // Continue = inject message, keep looping

pub struct HookRegistry { hooks: Vec<Arc<dyn Hook>> }  // run in registration order; first Block wins
```

**Why async + these 6 events:** they cover the Claude Agent SDK's high-value events (SessionStart, UserPromptSubmit, PreToolUse, PostToolUse, PreCompact, Stop). `Modify` enables input rewriting (e.g. force `--no-color`, pin paths into the workspace); `Stop` enables "don't finish until `cargo test` passes" verification without changing the loop.

Hook side effects (HTTP, files) run through the runtime so they are journaled under Restate. Phase 8 adds OTel spans; Phase 9 adds approval hooks; optional v1.1 **command hooks** (external script, JSON on stdin/stdout — Claude Code compatible) configured in `config/hooks.yaml`.

---

## Tests

| Test | Description |
|------|-------------|
| `query_loop_single_turn_answer` | Mock LLM returns text, no tools |
| `query_loop_tool_round_trip` | Mock LLM calls read_file → result fed back |
| `permission_denied_is_observation` | Denied `shell` → `is_error` result, loop continues |
| `permission_rule_patterns` | `shell(cargo test*)` allowed, `shell(rm*)` asks |
| `edit_file_unique_match` / `edit_file_stale_read` | Non-unique / stale edits rejected with actionable message |
| `docker_sandbox_exec` | Integration test — requires Docker |
| `docker_create_idempotent` | Second `create` with same name returns same container |
| `local_fs_blocks_traversal` | `../../etc/passwd` and symlink escapes rejected |
| `tool_result_clearing` | Old tool outputs replaced by stubs |
| `system_prompt_stable` | Prefix bytes identical across turns |
| `hook_pre_modify_and_block` | `Modify` rewrites input; `Block` returns error result |
| `skills_index_and_load` | SKILL.md frontmatter indexed; body loaded on demand |
| + spec conformance suite | [spec §14](agent-loop-spec.md) |

### Mock LLM pattern

```rust
struct MockLlmProvider {
    responses: Mutex<VecDeque<ModelResponse>>,
    requests: Mutex<Vec<ModelRequest>>,   // assert on what the loop sent (prefix stability, tool results)
}
// implements LlmProvider; Phase 12 adds CassetteProvider for recorded real responses
```

**Why trait abstraction:** `InMemoryRuntime` takes `dyn LlmProvider` + `dyn SandboxBackend` in tests; production uses config factories.

---

## Integration point for Phase 3

`QueryLoop::drive(&mut impl AgentRuntime, &mut LoopState) -> Result<RunOutcome, HarnessError>`. Phase 3 implements `RestateRuntime` (named `ctx.run` per LLM/tool step, `ctx.set` per checkpoint) — it does **not** re-implement the loop.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Token estimate inaccurate | Provider usage + delta estimate; conservative thresholds; LLM compaction in Phase 6 |
| grep on large repos slow | `head_limit`, timeout per tool, output spill |
| Model edits stale file view | `FileReadLedger` hash check in `edit_file` / `write_file` |

## Next phase

→ [phase-03-restate-session.md](phase-03-restate-session.md)
