# Agent Loop Specification (normative)

> **Status:** Planning — this is the contract every phase implements.  
> **Precedence:** If a phase doc conflicts with this spec, **this spec wins**; fix the phase doc.

Phases 2–9 each touch the loop (turns, tools, Restate, subagents, HITL). Without one contract, the in-memory loop (Phase 2) and the durable loop (Phase 3) drift into two implementations. This doc defines the loop once: message model, turn algorithm, stop conditions, tool contract, context/caching layout, durability rules, events, budgets, and trust boundaries.

---

## 1. Principles (2026 harness standard)

| # | Principle | Why | Source pattern |
|---|-----------|-----|----------------|
| 1 | **Simple loop first** — `while model returns tool calls: execute, append, repeat` | Most reliability comes from the harness around a simple loop, not from graph frameworks | Claude Agent SDK, OpenAI Agents SDK `Runner`, Codex |
| 2 | **Errors are observations** | Tool failures, denials, bad args go back to the model as `is_error` results so it can adapt; only *terminal* classes stop the run | Claude Code, Agents SDK |
| 3 | **Model decides "done", harness enforces budgets** | Natural `end_turn` is the success path; turns/tokens/cost/time are hard ceilings with graceful wrap-up | All major harnesses |
| 4 | **Append-only, cache-friendly context** | Prompt caching cuts cost/latency 50–90%; only compaction may rewrite history | Anthropic prompt caching, OpenAI prefix caching |
| 5 | **One loop, pluggable runtime** | Same code path in unit tests (in-memory) and production (Restate) | Ports & adapters ([architecture-extensibility.md](architecture-extensibility.md)) |
| 6 | **Every side effect is durable and replay-safe** | Crash/retry must not double-charge LLM calls, duplicate containers, or re-send notifications | Restate durable execution |
| 7 | **Untrusted content is data, never instructions** | Tool output, files, MCP, web, memory can carry prompt injection | OWASP LLM01, "lethal trifecta" |

---

## 2. Canonical message model (provider-neutral)

Chat Completions alone cannot represent everything modern models need to round-trip across tool turns: **reasoning items** (OpenAI Responses API `encrypted_content`, Anthropic `thinking` blocks with signatures) must be passed back unchanged or quality drops / the API rejects the request. The harness therefore owns a canonical model; adapters translate.

```rust
// crates/the-loop-types/src/message.rs
pub enum Role { System, User, Assistant, Tool }

pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

pub enum ContentBlock {
    Text { text: String },
    Image { media_type: String, data: ImageSource },          // url or base64
    ToolUse { id: String, name: String, input: serde_json::Value },
    ToolResult { tool_use_id: String, content: Vec<ToolResultPart>, is_error: bool },
    /// Opaque provider reasoning; adapters MUST round-trip it verbatim to the same provider.
    Reasoning { provider: String, summary: Option<String>, opaque: serde_json::Value },
}

pub enum StopReason { EndTurn, ToolUse, MaxTokens, ContentFilter, Refusal, Other(String) }

pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,   // cache read
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
}

pub struct ModelResponse {
    pub message: Message,            // role = Assistant
    pub stop_reason: StopReason,
    pub usage: Usage,
    pub model: String,               // resolved model id (for traces/cost)
}
```

### Adapter mapping

| Canonical | Chat Completions (DR Gateway, OpenAI-compatible) | OpenAI Responses API | Anthropic Messages (v2 adapter) |
|-----------|--------------------------------------------------|----------------------|---------------------------------|
| `ToolUse` | `tool_calls[].function` (args as JSON string) | `function_call` item | `tool_use` block |
| `ToolResult` | `role: tool` message per call | `function_call_output` item | `tool_result` block in user msg |
| `Reasoning` | dropped (not supported) | `reasoning` item, request `include: ["reasoning.encrypted_content"]`, `store: false` | `thinking` block incl. `signature` |
| `StopReason::MaxTokens` | `finish_reason: length` | `status: incomplete` | `stop_reason: max_tokens` |

**Why `store: false` on Responses API:** Restate is the source of truth for history; we do not want server-side conversation state (`previous_response_id`) that cannot be replayed or moved between providers.

**Rule:** a `Reasoning` block whose `provider` differs from the current request's provider is stripped by the adapter (switching models mid-session must not fail).

---

## 3. Turn algorithm

```mermaid
stateDiagram-v2
  [*] --> Prepare
  Prepare --> CallModel: context fits budget
  Prepare --> Compact: over compaction threshold
  Compact --> Prepare
  CallModel --> ExecuteTools: stop=ToolUse
  CallModel --> StopHooks: stop=EndTurn
  CallModel --> ContinueTruncated: stop=MaxTokens
  CallModel --> Failed: Refusal / ContentFilter / terminal error
  ContinueTruncated --> Prepare
  ExecuteTools --> CheckLimits
  CheckLimits --> Prepare: within budgets
  CheckLimits --> WrapUp: budget exhausted / doom loop
  StopHooks --> Prepare: hook injects "continue" (max N)
  StopHooks --> Done
  WrapUp --> Incomplete
  Done --> [*]
  Incomplete --> [*]
  Failed --> [*]
```

### Reference pseudocode

```rust
// crates/the-loop-harness/src/query_loop.rs
pub async fn drive<R: AgentRuntime>(&self, rt: &mut R, st: &mut LoopState) -> Result<RunOutcome, HarnessError> {
    loop {
        rt.drain_inbox(st).await?;                         // steering messages (§9)
        if let Some(stop) = self.limits.check(st, rt.now()) {
            return self.wrap_up(rt, st, stop).await;       // §4: one tool-less summary call
        }

        let req = self.context.prepare(st, &self.registry, &self.model_caps)?; // §6, deterministic
        let resp = rt.llm(&format!("llm.turn.{}", st.turn), req).await?;       // durable step
        st.usage.add(&resp.usage);
        st.last_input_tokens = resp.usage.input_tokens + resp.usage.cached_input_tokens;
        st.messages.push(resp.message.clone());
        rt.emit(AgentEvent::AssistantMessage { turn: st.turn, .. });

        match resp.stop_reason {
            StopReason::ToolUse => {
                let results = self.tools.execute_batch(rt, st, resp.tool_uses()).await; // §5
                st.messages.push(Message::tool_results(results));   // ALL results, original order
                st.doom.observe(resp.tool_uses());
            }
            StopReason::EndTurn => match self.hooks.on_stop(st).await? {
                StopDecision::Allow => return Ok(RunOutcome::done(st)),
                StopDecision::Continue(msg) if st.stop_hook_retries < MAX_STOP_RETRIES => {
                    st.stop_hook_retries += 1;
                    st.messages.push(Message::user(msg));      // e.g. "tests are failing: ..."
                }
                StopDecision::Continue(_) => return Ok(RunOutcome::done(st)),
            },
            StopReason::MaxTokens => self.handle_truncation(st, &resp)?,     // §4
            StopReason::Refusal | StopReason::ContentFilter => return Ok(RunOutcome::failed(st, resp.stop_reason)),
            StopReason::Other(r) => return Err(HarnessError::UnexpectedStop(r)),
        }

        st.turn += 1;
        rt.checkpoint(st).await?;                           // durable state, bounded size (§8)
        if rt.should_yield(st) { return Ok(RunOutcome::Yielded); }  // segment boundary (§9)
    }
}
```

**Why `drive` returns `Yielded`:** long runs are split into multiple Restate invocations (see §9) to bound journal size and let queued user messages in.

---

## 4. Stop conditions & termination

| Condition | Detection | Behavior | Final status |
|-----------|-----------|----------|--------------|
| Model finishes | `StopReason::EndTurn` + no tool uses | Run `Stop` hooks (e.g. "tests must pass"); hook may push a continue message (max 3) | `Done` |
| Output truncated, plain text | `MaxTokens`, last block is text | Append assistant partial + user "continue exactly where you stopped" | continues |
| Output truncated mid tool call | `MaxTokens` with unparseable tool args | Drop partial tool use, retry once with `max_tokens × 2` (capped by model caps); then error result | continues |
| Turn limit | `turn >= max_turns` | **Wrap-up:** one extra call with `tool_choice: none` asking for a status summary + remaining work | `Incomplete` |
| Token / cost budget | cumulative `Usage` × price table | Same wrap-up | `Incomplete` |
| Wall clock | `now - started_at > max_duration` (time from `rt.now()`) | Same wrap-up | `Incomplete` |
| Doom loop | same `(tool, hash(args))` 3× consecutively | Inject warning message "you repeated X 3 times; change approach"; at 5× → wrap-up | `Incomplete` |
| Refusal / content filter | stop reason | Record reason | `Failed` |
| Terminal infra error | auth 401/403, invalid config, exhausted Restate retry policy | Pair dangling tool uses with error results, persist | `Failed` |
| Cancellation | Restate cancel surfaces as terminal error at next await | Compensation (§9) | `Cancelled` |

**Why `Incomplete` ≠ `Failed`:** a budget stop with a good summary is a usable result (the user can continue the session); `Failed` means the run could not proceed.

---

## 5. Tool execution contract

### 5.1 Tool spec with annotations

MCP 2025 tool annotations are the de-facto vocabulary; built-in tools use the same fields so policies (parallelism, approval, replay) work uniformly for built-in and MCP tools.

```rust
pub struct ToolSpec {
    pub name: String,                     // ^[a-zA-Z0-9_-]{1,64}$ (provider limit)
    pub description: String,              // written for the model: when to use, when NOT to
    pub input_schema: serde_json::Value,  // JSON Schema (draft 2020-12 subset providers accept)
    pub annotations: ToolAnnotations,
    pub kind: ToolKind,
    pub timeout: Duration,                // default 120s; shell configurable
    pub max_output_tokens: usize,         // default 10_000; spill beyond (5.4)
}

pub struct ToolAnnotations {
    pub read_only: bool,         // readOnlyHint
    pub destructive: bool,       // destructiveHint
    pub idempotent: bool,        // idempotentHint — drives replay rules (§8)
    pub open_world: bool,        // openWorldHint — network/egress; drives trifecta rule (§13)
}

pub enum ToolKind {
    /// Pure side effect; runtime wraps in ctx.run (read_file, edit_file, shell, mcp_*).
    Local,
    /// Needs the durable runtime itself (spawn_subagent, request_approval). Never inside ctx.run.
    Durable,
}
```

**Why `ToolKind`:** Restate forbids using `ctx` inside `ctx.run`. Subagent spawning is a service call and approval is an awakeable — they must be executed by the runtime, not inside a journaled closure.

### 5.2 Per-call pipeline

```
parse args JSON ──fail──▶ is_error: "invalid JSON: <serde msg>"
  ▼
validate against input_schema (jsonschema crate) ──fail──▶ is_error: "<path>: <violation>"
  ▼
PermissionPolicy::decide(call) → Allow | Deny(reason) | Ask(prompt)
  │  Deny ──▶ is_error: "denied by policy: <reason>. Do not retry; choose another approach."
  │  Ask  ──▶ runtime.await_approval(...) (Phase 9) → Allow | Deny
  ▼
hooks.pre_tool_use(call) → Continue | Modify(new_input) | Block(reason)
  ▼
execute with timeout ──timeout──▶ is_error: "timed out after Ns"
  ▼
normalize + truncate/spill (5.4)
  ▼
hooks.post_tool_use(call, result)   // may append context, never rewrite history
  ▼
ToolResult { tool_use_id, content, is_error }
```

**Invariant:** every `ToolUse` in an assistant message gets **exactly one** `ToolResult` in the next message — including on deny, timeout, cancel, or wrap-up. Providers reject the next request otherwise.

### 5.3 Parallel tool calls

Models emit several tool calls per turn. Execution policy:

1. Walk calls in order, grouping **consecutive** calls with `read_only && kind == Local` into a batch.
2. Run each read-only batch concurrently (`futures::join_all`, capped by `max_parallel_tools`, default 8).
3. Run any non-read-only call alone, in order (writes and shell are order-sensitive).
4. Emit results in the **original call order**.

In the Restate runtime each call is its own named `ctx.run` (`tool.{turn}.{idx}.{name}`); the Rust SDK allows concurrent `ctx.run` futures, and replay restores completed ones.

### 5.4 Output limits & spill

- Cap each result at `max_output_tokens` (estimate chars/4).
- Over cap: write full output to `artifacts/{session}/tool-outputs/{tool_use_id}.txt`, return **head + tail + path + total size** (`"[truncated: 48,213 lines; full output: tool-outputs/abc.txt — use read_file with offset]"`).
- **Why at creation time, not only at compaction:** a single 2 MB `grep` result can overflow the window before compaction ever runs; spilling also keeps Restate journal entries small.

### 5.5 Core built-in tools (v1)

| Tool | Annotations | Notes |
|------|-------------|-------|
| `read_file(path, offset?, limit?)` | read_only, idempotent | Line-numbered output; records `(path, mtime/hash)` in `st.file_reads` |
| `edit_file(path, old_string, new_string, replace_all?)` | destructive=false, idempotent=false | **Primary edit tool.** `old_string` must match exactly once unless `replace_all`; fails if file changed since last `read_file` (stale-read guard) |
| `write_file(path, content)` | idempotent | New files / full rewrites only; existing file must have been read first |
| `glob_search(pattern, path?)` | read_only | Sorted by mtime; capped |
| `grep(pattern, path?, glob?, output_mode?)` | read_only | ripgrep semantics (`grep-searcher` crate or `rg` in sandbox) |
| `shell(command, timeout?, workdir?)` | destructive, open_world (if network enabled) | Runs **inside sandbox**; combined stdout/stderr + exit code; non-zero exit is a normal result, not `is_error` |
| `write_todos(todos[])` | idempotent | Full-list replace; rendered into the tail reminder (§6) |
| `load_skill(name)` | read_only | Agent Skills progressive disclosure (§6.3) |

**Why `edit_file` (string replace) over whole-file writes:** it is the pattern every leading coding harness converged on (Claude Code Edit, Cursor, Codex `apply_patch`): fewer output tokens, fewer accidental deletions, and verifiable failure when the model's view is stale. `apply_patch` (multi-file V4A diff) can be added later behind the same annotations.

---

## 6. Context layout & prompt caching

### 6.1 Request layout (stable prefix → volatile tail)

```
┌─ tools[]            sorted by name, schemas byte-stable          ┐
├─ system             base prompt + AGENTS.md + skills index       │ cached prefix
├─ messages[0..n-1]   append-only history (incl. compaction summary)┘
└─ messages[n]        latest turn + <system-reminder> tail block:
                      todos, scratchpad pointer, date, budget left, pending steering
```

Rules:
- **Never** put per-turn dynamic data (scratchpad summary, todos, timestamps, budgets) in the system prompt — it invalidates the whole cache every turn. Append it as a tail reminder on the newest user/tool-result message.
- Tool list and system prompt are computed once per session (or per agent definition) and stored; MCP `tools/list_changed` triggers a deliberate, logged cache break.
- Anthropic-style providers: set `cache_control` breakpoints at end of `system` and on the last message. OpenAI-style: automatic prefix caching; pass `prompt_cache_key = session_id` when supported. Adapters decide; the harness only guarantees prefix stability.
- Use `BTreeMap`/`IndexMap` (never `HashMap` iteration) for anything serialized into prompts — nondeterministic ordering silently breaks caching **and** Restate determinism.

### 6.2 Budget & compaction

Token accounting uses the **provider-reported** `usage` of the previous response plus a chars/4 estimate of what was appended since — far more accurate than estimating the whole window.

| Threshold (of `model_caps.context_window - reserved_output`) | Action | LLM call? | Cache impact |
|---|---|---|---|
| ≥ 60% | **Tool-result clearing**: replace tool results older than the last K turns with `[cleared: grep → 42 matches; full output in tool-outputs/x.txt]` | No | Breaks cache once, then stable |
| ≥ 85% | **Compaction**: summarize history (durable step) into a structured summary; keep system + last user message + summary + last 2 turns | Yes | Full reset (expected) |
| Compaction 3× in one session, or `handoff_hard_limit` | **Handoff reset** (Phase 6): write `handoff.json`, start fresh window from it | Yes | Full reset |

Compaction summary template (keeps what matters for continuation):

```
## Goal & constraints   ## Decisions made   ## Files touched (paths + why)
## Current state        ## Open problems / errors seen   ## Next steps
```

A `PreCompact` hook fires before compaction (Phase 11 uses it to flush memory candidates).

### 6.3 Instructions & skills

- **AGENTS.md** ([agents.md](https://agents.md)): load root file + nearest nested `AGENTS.md` for paths the agent works in (closest wins); cap at ~32 KB.
- **Skills** follow the open **Agent Skills** format (`config/skills/<name>/SKILL.md` with YAML frontmatter `name`, `description`, optional `allowed-tools`; plus `scripts/`, `references/`). Only `name + description` of each skill go in the system prompt (~50–100 tokens each); `load_skill` returns the body; referenced files are read on demand. **Why:** same skill folders work in Claude Code, Codex, and Cursor; progressive disclosure keeps the prefix small and stable.

---

## 7. One loop, two runtimes (`AgentRuntime`)

Phase 2 and Phase 3 must share `QueryLoop::drive`. Durability is injected through a runtime trait instead of re-implementing the loop inside the Restate handler.

```rust
// crates/the-loop-harness/src/runtime.rs
#[allow(async_fn_in_trait)]
pub trait AgentRuntime {
    async fn llm(&mut self, step: &str, req: ModelRequest) -> Result<ModelResponse, HarnessError>;
    async fn run_local_tool(&mut self, step: &str, call: &ToolUse, tool: &dyn Tool) -> ToolResult;
    async fn spawn_subagent(&mut self, handoff: SubagentHandoff) -> Result<SubagentReport, HarnessError>;
    async fn await_approval(&mut self, req: ApprovalRequest) -> Result<ApprovalDecision, HarnessError>;
    async fn checkpoint(&mut self, st: &LoopState) -> Result<(), HarnessError>;
    async fn drain_inbox(&mut self, st: &mut LoopState) -> Result<(), HarnessError>;
    fn emit(&mut self, ev: AgentEvent);
    fn now(&self) -> DateTime<Utc>;       // deterministic in Restate (journaled)
    fn uuid(&mut self) -> Uuid;           // ctx.rand_uuid() in Restate
    fn should_yield(&self, st: &LoopState) -> bool;
}
```

| Implementation | Crate | Behavior |
|----------------|-------|----------|
| `InMemoryRuntime` | `the-loop-harness` | Direct calls; `MockLlmProvider`; auto-approve or scripted approvals; never yields |
| `RestateRuntime<'ctx>` | `the-loop-restate` | `llm` / `run_local_tool` → named `ctx.run(...)` with retry policy; `spawn_subagent` → `WorkerClient` call; `await_approval` → awakeable + timer; `checkpoint` → `ctx.set`; `now` → journaled; `uuid` → `ctx.rand_uuid()` |

**Why generic `R: AgentRuntime` (not `dyn`):** `RestateRuntime` borrows the handler context (`ObjectContext<'ctx>`), and async-fn-in-trait with generics avoids `Send`/object-safety friction. Verify `Send` bounds against the pinned `restate-sdk` early in Phase 3 (spike day 1).

Retry policy per step type (Restate `RunRetryPolicy`):

| Step | Adapter retries | Restate retries | Then |
|------|-----------------|-----------------|------|
| LLM call | 2 (honor `Retry-After`, jittered backoff) | max 5, exp backoff to 60s | Terminal → wrap-up/Failed |
| Local tool | 0 | max 3 for infra errors only (sandbox unreachable) | Error `ToolResult` (loop continues) |
| Tool logical failure (non-zero exit, file not found) | — | **never** — return as result | model adapts |

---

## 8. Durability, idempotency & replay

`ctx.run` gives **at-least-once** execution of the closure (a crash after the side effect but before the journal ack re-runs it). Design every step for that:

| Side effect | Rule |
|-------------|------|
| LLM call | Inside `ctx.run`; replay returns journaled response (no double charge after ack) |
| Sandbox create | Inside `ctx.run`; **deterministic name** `tl-{session_id}-{agent_id}`; implementation is get-or-create; handle persisted in state |
| Sandbox destroy | Inside `ctx.run`; idempotent (404 = success) |
| `write_file` / `edit_file` | `write_file` is naturally idempotent; `edit_file` re-run fails safely (old_string no longer present → treat "new_string already present" as success) |
| `shell` | Not idempotent. Accept at-least-once; mark annotation; for known-dangerous commands require approval (Phase 9) |
| Memory writes | Record ids from `rt.uuid()`; store upserts by id |
| Notifications / webhooks | Inside `ctx.run`; send idempotency key = step name + session id |
| Time, randomness, UUIDs | Only via `rt.now()` / `rt.uuid()` — never `Utc::now()` or `Uuid::new_v4()` in loop code |

### State size discipline

- **Do not** `ctx.set` the full message history every turn — the journal records every `set`, so history × turns grows quadratically.
- Store messages as **per-turn keys** (`msg:{turn:06}` ⇒ that turn's assistant + tool-result messages) plus a small `loop_state` key (status, turn, usage, budgets, todos, sandbox handle, artifact refs, event cursor).
- Tool outputs above ~16 KB live in artifacts; messages hold the truncated form.
- Target: every journal entry < 1 MB (Restate has a configurable message size limit — set and document it).

---

## 9. Session lifecycle, multi-turn, steering, cancel

### 9.1 Handlers

```rust
#[restate_sdk::object]
pub trait Session {
    /// Append a user message and drive the loop. Used for the first goal AND follow-ups.
    async fn submit(msg: UserMessage) -> Result<TurnSummary, HandlerError>;
    /// Continue a yielded run (self-invoked). No-op if idle.
    async fn resume() -> Result<TurnSummary, HandlerError>;
    #[shared] async fn status() -> Result<StatusResponse, HandlerError>;
    #[shared] async fn events(since: u64) -> Result<Vec<AgentEvent>, HandlerError>;
    #[shared] async fn approve(req: ApproveRequest) -> Result<(), HandlerError>;   // resolves awakeable only
}
```

**Restate constraint:** `#[shared]` handlers have **read-only** state. They may read state and resolve awakeables; they may **not** `ctx.set`. Any state change (clearing a pending approval, marking cancelled) happens in the exclusive handler after it resumes.

### 9.2 Segmented long runs

After `turns_per_invocation` (default 10) or when journal bytes exceed a threshold, `should_yield` returns true; the handler checkpoints and calls `ctx.object_client::<SessionClient>(key).resume().send()` (one-way, never awaited — no self-deadlock) and returns.

**Why:** bounds journal size for days-long tasks, gives fast recovery (replay only the current segment), and releases the exclusive lock so queued `submit` calls (user follow-ups / steering) interleave at segment boundaries. Both `submit` and `resume` call the same `drive()`.

### 9.3 Steering mid-segment (v1.1)

Optional `SessionInbox` Virtual Object (same key) with exclusive `push(msg)` and `drain()`; `drain_inbox` calls it at each turn start and appends messages as user content. Separate object ⇒ no lock conflict with the running `submit`.

### 9.4 CLI invocation pattern

- `the-loop run "goal"` → `POST {ingress}/Session/{id}/submit/send` (async) with `idempotency-key` header → prints `session_id` → `the-loop watch {id}` polls `events(since)`.
- `--wait` attaches: `GET {ingress}/restate/invocation/{invocation_id}/attach`.
- Follow-up: `the-loop run --session {id} "now add tests"`.
- **Why async send:** an HTTP request held open for hours breaks on proxies/laptop sleep; idempotency key makes CLI retries safe.

### 9.5 Cancellation & compensation

`the-loop cancel {id}` uses the Restate admin API to cancel the in-flight invocation (Restate propagates cancellation to child `Worker` calls). In the handler, cancellation surfaces as a terminal error at the next await; `drive` catches it and runs compensation:

1. Add error `ToolResult`s for any dangling `ToolUse` (keeps history valid for a later follow-up).
2. Set `status = Cancelled`, checkpoint.
3. Destroy sandbox (`ctx.run`) unless `keep_sandbox_on_cancel`.
4. Emit `AgentEvent::Cancelled`, return.

---

## 10. Events & progress

```rust
pub enum AgentEvent {
    TurnStarted { turn: u32 },
    AssistantMessage { turn: u32, text_preview: String },
    ToolStarted { id: String, name: String, input_preview: String },
    ToolFinished { id: String, is_error: bool, duration_ms: u64, output_preview: String },
    ApprovalRequested { awakeable_id: String, action: String, risk: RiskLevel },
    SubagentStarted { subagent_id: String, agent_type: String },
    SubagentFinished { subagent_id: String, status: SubagentStatus },
    Compacted { before_tokens: u64, after_tokens: u64 },
    Usage { turn: u32, usage: Usage, cost_usd: f64 },
    Finished { status: TaskStatus },
}
```

- Stored as a bounded ring buffer (last 500, monotonic `seq`) written with `checkpoint` (one `ctx.set` per turn, not per event).
- `events(since)` shared handler → CLI `watch`. Same stream feeds OTel (Phase 8) and evals (Phase 12).
- Token-level streaming is **v2**: `ctx.run` results are atomic, so live tokens need a side channel (adapter streams SSE to a pub/sub keyed by session while returning the aggregate to the journal). Design the adapter API with an optional `on_delta` callback now so this is additive.

---

## 11. Budgets & cost accounting

```yaml
# config/harness.yaml (loaded via figment, see Phase 8)
limits:
  max_turns: 50
  max_total_tokens: 2_000_000
  max_cost_usd: 10.0
  max_duration_secs: 86400
  max_parallel_tools: 8
  turns_per_invocation: 10
  max_stop_hook_retries: 3
  doom_loop_warn: 3
  doom_loop_stop: 5
```

- Cost = `Usage` × price table in `config/models.yaml` (input, cached input, output per Mtok).
- **Subagents draw from the parent budget:** handoff carries `budget_remaining`; child report returns `usage`; parent deducts. Prevents fan-out from multiplying spend unnoticed.

---

## 12. Model registry (single source of truth)

Three places previously chose models (`agents.yaml`, Phase 5 `models.yaml`, Phase 8 `default_*_model`). Consolidate:

```yaml
# config/models.yaml
models:
  sonnet:
    provider: datarobot
    id: datarobot/anthropic/claude-sonnet-4-5-20250929   # pin from `the-loop models` at build time
    context_window: 200000
    max_output_tokens: 16000
    supports: { tools: true, parallel_tool_calls: true, json_schema: true, reasoning: true, prompt_cache: true }
    price_per_mtok: { input: 3.0, cached_input: 0.3, output: 15.0 }
  fast:
    provider: openai_compatible
    id: gpt-5-mini
    context_window: 400000
    max_output_tokens: 32000
    supports: { tools: true, parallel_tool_calls: true, json_schema: true, reasoning: true, prompt_cache: true }
    price_per_mtok: { input: 0.25, cached_input: 0.025, output: 2.0 }

roles:            # agents.yaml refers to roles or aliases, never raw ids
  main: sonnet
  planner: sonnet
  judge: sonnet
  worker: fast
  summarizer: fast
  embedder: null  # see Phase 11
fallbacks:
  sonnet: [fast]  # on repeated 5xx/overload, after Restate retries
```

`ContextPipeline` reads `context_window`; the loop sets `parallel_tool_calls`/`response_format` only when `supports` allows; cost uses `price_per_mtok`. Startup validation fails fast on unknown aliases.

---

## 13. Trust boundaries & safety

| Rule | Enforcement point |
|------|-------------------|
| Tool output, file content, MCP results, web pages, recalled memory are **untrusted data** — only ever placed in `ToolResult` blocks, never in `system` | `ContextPipeline` |
| **Lethal trifecta:** if a session has (a) private data access, (b) untrusted input, and (c) an `open_world` egress tool, egress tools require approval | `PermissionPolicy` (uses annotations) |
| Secrets never enter prompts, sandbox env, events, or logs; use `secrecy::SecretString`; redact known key patterns in event previews | adapters, `emit` |
| Sandbox network default **none**; egress only via allowlist proxy when a task needs it | `SandboxBackend` config |
| Shell command allowlist is **UX, not a security boundary** (`cargo test; curl evil` bypasses prefix checks) — the container is the boundary | doc + sandbox |
| Memory writes derived from untrusted content are tagged `source: untrusted` and never auto-injected | Phase 11 |
| Subagents inherit **at most** the parent's permissions (intersection) | Phase 4 |

---

## 14. Spec conformance tests

Implemented in Phase 2 against `InMemoryRuntime`, re-run in Phase 3 against Restate:

| Test | Asserts |
|------|---------|
| `every_tool_use_gets_result` | Including deny / timeout / cancel / wrap-up paths |
| `denied_tool_is_observation` | Loop continues; model sees `is_error` |
| `invalid_args_repair` | Schema error returned; next turn succeeds |
| `parallel_read_only_batch` | Read-only calls overlap in time; results in call order |
| `writes_are_sequential` | `edit_file` + `shell` never overlap |
| `max_tokens_text_continues` / `max_tokens_tool_retry` | Truncation handling |
| `max_turns_wraps_up` | Final tool-less call; status `Incomplete` |
| `doom_loop_detected` | Warning at 3, stop at 5 |
| `stop_hook_forces_continue` | Capped at `max_stop_hook_retries` |
| `prefix_stable_across_turns` | Serialized tools+system byte-identical turn to turn |
| `spill_large_output` | Result truncated, artifact written |
| `reasoning_round_trip` | `Reasoning` block re-sent unchanged to same provider, stripped for another |
| `replay_no_duplicate_effects` (Restate) | Kill mid-turn → no second LLM charge, no second container |

---

## References

- Anthropic — [Building effective agents](https://www.anthropic.com/engineering/building-effective-agents), [Effective context engineering](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents), [Prompt caching](https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching)
- [Claude Agent SDK](https://docs.anthropic.com/en/docs/claude-code/sdk) — loop, hooks, permissions, subagents
- [OpenAI Agents SDK](https://openai.github.io/openai-agents-python/) — Runner loop, guardrails, handoffs, tracing
- [OpenAI Responses API — reasoning items](https://platform.openai.com/docs/guides/reasoning)
- [MCP specification](https://modelcontextprotocol.io/specification) — tool annotations, structured output
- [Agent Skills](https://agentskills.io) · [AGENTS.md](https://agents.md)
- [OpenTelemetry GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/)
- [Restate Rust SDK](https://docs.restate.dev/develop/rust) — `ctx.run`, retry policies, awakeables, cancellation
