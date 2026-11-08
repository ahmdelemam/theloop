# Phase 3 — Restate Session Virtual Object (`the-loop-restate`)

**Depends on:** [Phase 2](phase-02-harness-core.md)  
**Blocks:** Phase 4, 5, 6, 9  
**Estimated effort:** 5–7 days

## Goals

Wire the harness into **Restate durable execution**. A `Session` Virtual Object owns per-task state, survives crashes, and exposes shared handlers for status/cancel.

## Acceptance criteria

- [ ] `Session` Virtual Object registered on `:9080` with `submit`, `resume`, `status`, `events` handlers ([spec §9](agent-loop-spec.md))
- [ ] `RestateRuntime` implements `AgentRuntime`; `submit` calls the **same** `QueryLoop::drive` as Phase 2
- [ ] Every LLM/tool step is a **named** `ctx.run` with an explicit retry policy
- [ ] State stored as small `loop_state` + per-turn `msg:{turn}` keys (no full-history rewrite per turn)
- [ ] Sandbox create/destroy journaled and idempotent (deterministic name); handle persisted in state
- [ ] Long runs segment every `turns_per_invocation` via one-way `resume` self-send
- [ ] Follow-up `submit` on an existing session continues the conversation
- [ ] `status`/`events` shared handlers are **read-only** and don't block `submit`
- [ ] Crash recovery test: kill worker mid-turn → restart → no duplicate LLM call or container
- [ ] CLI uses async `/send` + `idempotency-key`; `restate deployments register` works

---

## Research summary

### Restate service types

| Type | Use when | the-loop usage |
|------|----------|----------------|
| **Service** | Stateless handlers | Planner, Worker, Judge |
| **Virtual Object** | Stateful entity, single-writer per key | **Session** (key = session_id) |
| **Workflow** | Exactly-once `run` + signals | Not used — Session VO fits better |

**Why Virtual Object for Session:**
- One task = one `session_id` key
- Exclusive `submit`/`resume` handlers write K/V state (no races); calls for the same key queue in order
- `#[shared]` handlers for concurrent `status` / `events` reads and `approve` (awakeable resolve)
- Matches Claude/Cursor "one conversation = one session" — follow-ups reuse the key

**Constraint:** shared handlers get `SharedObjectContext` — they can **read** state and resolve awakeables, but **cannot `ctx.set`/`clear`**. Any state change must happen in an exclusive handler.

**Verify in spike (day 1):** that state written by an in-flight exclusive invocation is visible to `status` (so progress polling works) with the pinned server/SDK; if not, progress goes to the events side channel (spec §10) instead.

Reference: [Restate Rust SDK — Virtual Objects](https://docs.restate.dev/develop/rust)

### Durable steps: `ctx.run`

```rust
let response = ctx
    .run(|| async { provider.complete(request, None).await.map(Json).map_err(classify) })
    .name("llm.turn.3")
    .await?;
```

Rules from [ContextSideEffects](https://docs.rs/restate-sdk/latest/restate_sdk/context/trait.ContextSideEffects.html):
1. **Immediately await** `ctx.run` before other context calls
2. **Never use `ctx` inside the closure** (no nested `ctx.run`, no service calls)
3. Configure retry policy on transient failures

On replay: completed `ctx.run` steps return journaled result — **LLM not called again**.

**At-least-once caveat:** if the worker crashes after the side effect but before the journal entry is acknowledged, the closure runs again. Every step must be idempotent or tolerate a repeat — rules per side effect in [spec §8](agent-loop-spec.md).

Name every step (`.name("llm.turn.7")`, `.name("tool.7.2.shell")`) — names show in the Restate UI and make journal mismatches debuggable.

### Service communication

```rust
// Call Worker service (Phase 4)
let result = ctx
    .service_client::<WorkerClient>()
    .execute(handoff)
    .call()
    .await?;
```

Reference: [ContextClient](https://docs.rs/restate-sdk/latest/restate_sdk/context/trait.ContextClient.html)

**Warning:** Request-response from Virtual Object to same object's exclusive handler → deadlock. Workers are separate services.

### State in Virtual Object

```rust
ctx.set("loop_state", &Json(header));                     // exclusive handlers only
let header: Option<Json<LoopStateHeader>> = ctx.get("loop_state").await?;
```

State updates are journaled with execution — never out of sync with handler progress.

Reference: [Restate state guide](https://docs.restate.dev/develop/rust) — K/V per object key

---

## Service definition

### `Session` Virtual Object trait

```rust
#[restate_sdk::object]
pub trait Session {
    /// First goal AND follow-ups: append user message, drive loop until done or segment yield.
    async fn submit(msg: Json<UserMessage>) -> Result<Json<TurnSummary>, HandlerError>;
    /// Self-invoked continuation after a segment yield. No-op if idle.
    async fn resume() -> Result<Json<TurnSummary>, HandlerError>;
    #[shared]
    async fn status() -> Result<Json<StatusResponse>, HandlerError>;
    #[shared]
    async fn events(since: u64) -> Result<Json<Vec<AgentEvent>>, HandlerError>;
    // Phase 9 adds: #[shared] async fn approve(req) — resolves awakeable only.
}
```

**Why no `cancel` handler:** a shared handler cannot write `Cancelled` into state, and an exclusive one would queue behind the running `submit`. Cancellation uses the Restate admin API; the running handler observes it and compensates ([spec §9.5](agent-loop-spec.md), Phase 9).

### State layout (`the-loop-types`)

| Key | Type | Written | Why |
|-----|------|---------|-----|
| `loop_state` | `LoopStateHeader` (small) | every checkpoint | status, turn, usage, budgets, todos, sandbox handle, artifact refs |
| `msg:{turn:06}` | `Vec<Message>` | once per turn | assistant message + tool results of that turn — never rewritten (except compaction) |
| `history_head` | `u32` | on compaction | first live turn after compaction; older keys cleared |
| `events` | ring buffer (≤500) | every checkpoint | `events(since)` for CLI watch |

```rust
#[derive(Serialize, Deserialize, Clone)]
pub struct UserMessage {
    pub text: String,
    pub agent: Option<String>,        // default "main"
    pub overrides: Option<RunOverrides>, // model alias, limits
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct LoopStateHeader {
    pub status: TaskStatus,
    pub turn: u32,
    pub history_head: u32,
    pub usage: Usage,
    pub cost_usd: f64,
    pub started_at: Option<DateTime<Utc>>,   // from journaled time, never Utc::now() in handler
    pub sandbox: Option<SandboxHandle>,
    pub todos: Vec<Todo>,
    pub pending_approval: Option<PendingApproval>,
    pub final_answer: Option<String>,
    pub error: Option<String>,
    pub event_seq: u64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub enum TaskStatus { #[default] Idle, Running, AwaitingApproval, Done, Incomplete, Failed, Cancelled }
```

**Why per-turn keys:** every `ctx.set` is journaled; writing the full history each turn makes the journal grow quadratically and quickly hits Restate's message size limit on long sessions.

### `RestateRuntime` (the only Restate-specific loop code)

```rust
pub struct RestateRuntime<'a, 'ctx> {
    ctx: &'a ObjectContext<'ctx>,
    app: Arc<AppState>,                  // providers, sandbox backend, registry built at startup
    turns_this_invocation: u32,
    pending_events: Vec<AgentEvent>,
}

impl AgentRuntime for RestateRuntime<'_, '_> {
    async fn llm(&mut self, step: &str, req: ModelRequest) -> Result<ModelResponse, HarnessError> {
        let p = self.app.llm_for(&req.model);
        self.ctx.run(|| async move { p.complete(req, None).await.map(Json).map_err(classify) })
            .name(step)
            .retry_policy(self.app.retry.llm.clone())
            .await
            .map(|Json(r)| r)
            .map_err(HarnessError::from)
    }

    async fn run_local_tool(&mut self, step: &str, call: &ToolUse, tool: &dyn Tool) -> ToolResult {
        // ctx.run returning ToolResult (logical errors are Ok(is_error=true));
        // only ToolError::Infra is retried by the policy.
    }

    async fn checkpoint(&mut self, st: &LoopState) -> Result<(), HarnessError> {
        self.ctx.set(&format!("msg:{:06}", st.turn), &st.turn_messages());
        self.ctx.set("loop_state", &st.header());
        self.ctx.set("events", &st.events_ring(self.pending_events.drain(..)));
        self.turns_this_invocation += 1;
        Ok(())
    }

    fn should_yield(&self, st: &LoopState) -> bool {
        self.turns_this_invocation >= self.app.limits.turns_per_invocation
    }
    // spawn_subagent (Phase 4), await_approval (Phase 9), now/uuid via ctx
}
```

### `submit` handler

```rust
async fn submit(&self, ctx: ObjectContext<'_>, Json(msg): Json<UserMessage>) -> Result<Json<TurnSummary>, HandlerError> {
    let mut st = LoopState::load(&ctx).await?;                // header + live msg:* keys
    if st.is_new() {
        st.init(&self.app, &msg, journaled_now(&ctx).await?);  // frozen system prompt + tools
        st.sandbox = Some(ensure_sandbox(&ctx, &self.app, ctx.key()).await?); // ctx.run, get-or-create
    }
    st.push_user(msg.text);
    drive_and_settle(&ctx, &self.app, st).await
}

async fn resume(&self, ctx: ObjectContext<'_>) -> Result<Json<TurnSummary>, HandlerError> {
    let st = LoopState::load(&ctx).await?;
    if st.status != TaskStatus::Running { return Ok(Json(st.summary())); }   // idempotent no-op
    drive_and_settle(&ctx, &self.app, st).await
}

async fn drive_and_settle(ctx: &ObjectContext<'_>, app: &Arc<AppState>, mut st: LoopState) -> Result<Json<TurnSummary>, HandlerError> {
    let mut rt = RestateRuntime::new(ctx, app.clone());
    let outcome = app.query_loop_for(&st.agent).drive(&mut rt, &mut st).await;
    match outcome {
        Ok(RunOutcome::Yielded) => {
            ctx.object_client::<SessionClient>(ctx.key()).resume().send();   // one-way: no self-deadlock
        }
        Ok(o) => st.finish(o),
        Err(e) if e.is_cancellation() => compensate(ctx, app, &mut st).await?,  // spec §9.5
        Err(e) => st.fail(e),
    }
    rt.checkpoint(&st).await?;
    Ok(Json(st.summary()))
}
```

**Why sandbox is created in `submit` but kept across follow-ups:** the workspace is part of the conversation; it is destroyed on `Done`/`Failed`/`Cancelled` after a configurable idle TTL (reaper in Phase 8), not after each answer.

### `status` / `events` shared handlers

```rust
async fn status(&self, ctx: SharedObjectContext<'_>) -> Result<Json<StatusResponse>, HandlerError> {
    let h: LoopStateHeader = ctx.get::<Json<_>>("loop_state").await?.map(|j| j.0).unwrap_or_default();
    Ok(Json(StatusResponse::from_header(ctx.key(), &h)))
}

async fn events(&self, ctx: SharedObjectContext<'_>, since: u64) -> Result<Json<Vec<AgentEvent>>, HandlerError> {
    let ring: EventRing = ctx.get::<Json<_>>("events").await?.map(|j| j.0).unwrap_or_default();
    Ok(Json(ring.since(since)))
}
```

**Why shared:** CLI polls while `submit` executes — no lock contention, read-only by construction.

---

## HTTP server bootstrap

```rust
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    HttpServer::new(
        Endpoint::builder()
            .bind(SessionImpl.serve())
            // Phase 4+: .bind(WorkerImpl.serve())
            .build(),
    )
    .listen_and_serve("0.0.0.0:9080".parse().unwrap())
    .await;
}
```

CLI `the-loop serve` calls this binary.

### Registration

```bash
restate deployments register http://localhost:9080 --force --yes   # --force: local dev only
curl -s http://localhost:8080/Session/my-session-id/submit/send \
  -H 'content-type: application/json' \
  -H 'idempotency-key: 7f3c-demo' \
  -d '{"text": "Hello"}'
curl -s http://localhost:8080/Session/my-session-id/status
```

---

## CLI wiring (minimal)

```rust
// the-loop run "goal"            -> new session
// the-loop run --session ID "…"  -> follow-up on existing session
let session_id = args.session.unwrap_or_else(|| Uuid::new_v4().to_string());
let url = format!("{ingress}/Session/{session_id}/submit/send");   // async invocation
let resp: SendResponse = http.post(url)
    .header("idempotency-key", Uuid::new_v4().to_string())          // safe CLI retries
    .json(&UserMessage { text: goal, ..Default::default() })
    .send().await?.json().await?;
println!("session_id={session_id} invocation_id={}", resp.invocation_id);
// default: follow events; --detach: exit; --wait: GET {ingress}/restate/invocation/{id}/attach
```

**Why `/send` instead of a blocking call:** a request held open for hours dies on proxies, timeouts, and laptop sleep; the session keeps running either way, and `the-loop watch` polls `events(since)`.

CLI commands after this phase: `serve`, `run [--session] [--detach|--wait]`, `watch <id>`, `status <id>`, `models`.

---

## Error handling

| Error type | Restate behavior | Our mapping |
|------------|------------------|-------------|
| Transient LLM 429/5xx | Retry `ctx.run` per policy (bounded) | After exhaustion → terminal → loop wrap-up/Failed |
| Tool logical failure | None — returned as `Ok(ToolResult{is_error})` | Model adapts (spec §2 principle 2) |
| Sandbox unreachable | Retry `ctx.run` (max 3) | Then error `ToolResult` |
| Permission denied | None — tool result | Model picks another approach |
| Auth 401/403, invalid config | `TerminalError` | `TaskStatus::Failed` with message |
| Cancellation | Terminal error at next await | Compensation → `Cancelled` |

```rust
use restate_sdk::errors::TerminalError;
return Err(TerminalError::new("model returned invalid plan JSON").into());
```

---

## Tests

| Test | Type |
|------|------|
| `loop_state_serde` | Unit |
| `spec_conformance_on_restate` | Re-run Phase 2 spec suite through `RestateRuntime` |
| `handler_integration` | Restate testcontainers (sdk-rust test utilities — verify crate name at pin time) |
| `replay_skips_llm` | Kill process mid-turn; wiremock asserts exactly one LLM request per turn |
| `sandbox_not_duplicated_on_replay` | Kill after create; one container with deterministic name |
| `segment_yield_and_resume` | 25-turn mock run with `turns_per_invocation=10` → 3 invocations, same result |
| `follow_up_preserves_history` | Second `submit` sees first conversation |
| `journal_size_bounded` | Per-turn journal growth independent of turn number |

Restate provides [tour examples in Rust](https://github.com/restatedev/examples/tree/main/rust) — use `basics/p0_durable_execution.rs` as reference.

**Spike first (day 1):** borrow `ObjectContext` inside `RestateRuntime` across the generic `drive` future, concurrent `ctx.run` futures for parallel tools, and shared-handler state visibility. These three decide whether the single-loop design needs adjustment.

---

## SDK version pinning

From [sdk-rust README](https://github.com/restatedev/sdk-rust):
- Pin `restate-sdk = "0.7"` (or latest compatible with server 1.6)
- Document matrix in `docs/DECISIONS.md` ADR-002

**Note:** Rust SDK is actively developed — pin and upgrade deliberately.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Non-determinism in handler | Only non-determinism inside `ctx.run`; time/uuid via runtime; `BTreeMap`/`IndexMap` for prompt-affecting data |
| Large state in K/V | Per-turn keys; tool outputs > 16 KB spilled to artifacts; K/V holds refs |
| VO deadlock on self-call | Never *await* a call to the same object; self-continuation is one-way `.send()` |
| Handler code change while invocations in flight | Journal mismatch on replay — drain or version deployments (`restate deployments register` new endpoint, keep old until drained) |

## Next phase

→ [phase-04-subagents.md](phase-04-subagents.md)
