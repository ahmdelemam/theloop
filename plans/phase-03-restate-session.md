# Phase 3 — Restate Session Virtual Object (`the-loop-restate`)

**Depends on:** [Phase 2](phase-02-harness-core.md)  
**Blocks:** Phase 4, 5, 6, 9  
**Estimated effort:** 4–5 days

## Goals

Wire the harness into **Restate durable execution**. A `Session` Virtual Object owns per-task state, survives crashes, and exposes shared handlers for status/cancel.

## Acceptance criteria

- [ ] `Session` Virtual Object registered on `:9080`
- [ ] `run` handler executes `QueryLoop` with all LLM/tool calls inside `ctx.run()`
- [ ] `TaskState` persisted in Virtual Object K/V after each turn
- [ ] `status` shared handler returns progress without blocking `run`
- [ ] Crash recovery: kill worker mid-run → restart → resumes from journal (manual test)
- [ ] `restate deployments register` + `curl` ingress invocation works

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
- Exclusive `run` handler writes K/V state (no races)
- `#[shared]` handlers for concurrent `status` / `approve` reads
- Matches Claude/Cursor "one conversation = one session"

Reference: [Restate Rust SDK — Virtual Objects](https://docs.restate.dev/develop/rust)

### Durable steps: `ctx.run`

```rust
let response = ctx
    .run(|| async {
        gateway.chat_completions(request).await
    })
    .await?;
```

Rules from [ContextSideEffects](https://docs.rs/restate-sdk/latest/restate_sdk/context/trait.ContextSideEffects.html):
1. **Immediately await** `ctx.run` before other context calls
2. **Never use `ctx` inside the closure** (no nested `ctx.run`, no service calls)
3. Configure retry policy on transient failures

On replay: completed `ctx.run` steps return journaled result — **LLM not called again**.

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
ctx.set("task_state", &task_state).await?;
let state: Option<TaskState> = ctx.get("task_state").await?;
```

State updates are journaled with execution — never out of sync with handler progress.

Reference: [Restate state guide](https://docs.restate.dev/develop/rust) — K/V per object key

---

## Service definition

### `Session` Virtual Object trait

```rust
#[restate_sdk::object]
pub trait Session {
    async fn run(goal: RunRequest) -> Result<RunResponse, HandlerError>;
    #[shared]
    async fn status() -> Result<StatusResponse, HandlerError>;
    #[shared]
    async fn cancel() -> Result<(), HandlerError>;
}
```

### `RunRequest` / `TaskState` (`the-loop-types`)

```rust
#[derive(Serialize, Deserialize, Clone)]
pub struct RunRequest {
    pub goal: String,
    pub model: Option<String>,
    pub max_turns: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct TaskState {
    pub goal: String,
    pub status: TaskStatus,  // Planning | Running | Synthesizing | Done | Failed
    pub turn: u32,
    pub messages: Vec<ChatMessage>,
    pub final_answer: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum TaskStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}
```

### `run` handler implementation sketch

```rust
async fn run(
    &self,
    mut ctx: ObjectContext<'_>,
    req: RunRequest,
) -> Result<RunResponse, HandlerError> {
    let session_id = ctx.key().to_string();
    let mut state = TaskState {
        goal: req.goal.clone(),
        status: TaskStatus::Running,
        ..Default::default()
    };
    ctx.set("task_state", &state).await?;

    let gateway = build_provider_from_config(&app_config.llm)?;  // Arc<dyn LlmProvider>
    let loop_config = QueryLoopConfig { /* ... */ };

    for turn in 0..loop_config.max_turns {
        // 1. Context pipeline (deterministic — no ctx.run needed)
        let messages = context_pipeline.prepare(&state)?;

        // 2. Durable LLM call
        let request = ChatRequest { messages, .. };
        let response = ctx
            .run(|| {
                let p = provider.clone();
                let req = request.clone();
                async move { p.chat_completions(req).await }
            })
            .await
            .map_err(HandlerError::from)?;

        // 3. Process tool calls
        if let Some(calls) = response.tool_calls() {
            for call in calls {
                let result = ctx
                    .run(|| execute_tool_locally(&session_id, &call))
                    .await?;
                state.messages.push(tool_result(call, result));
            }
        } else {
            state.final_answer = response.text();
            state.status = TaskStatus::Done;
            break;
        }

        state.turn = turn;
        ctx.set("task_state", &state).await?;
    }

    Ok(RunResponse { session_id, answer: state.final_answer })
}
```

### `status` shared handler

```rust
async fn status(&self, ctx: SharedObjectContext<'_>) -> Result<StatusResponse, HandlerError> {
    let state: TaskState = ctx.get("task_state").await?.unwrap_or_default();
    Ok(StatusResponse {
        session_id: ctx.key().to_string(),
        status: state.status,
        turn: state.turn,
        goal: state.goal,
    })
}
```

**Why shared:** CLI polls status while `run` executes — no lock contention on reads.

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
restate deployments register http://localhost:9080 --force --yes
curl -s http://localhost:8080/Session/my-session-id/run \
  -H 'content-type: application/json' \
  -d '{"goal": "Hello"}'
```

---

## CLI wiring (minimal)

```rust
// the-loop run "goal"
let session_id = Uuid::new_v4().to_string();
let ingress = std::env::var("RESTATE_INGRESS_URL")?;
let url = format!("{ingress}/Session/{session_id}/run");
reqwest::Client::new().post(url).json(&RunRequest { goal }).send().await?;
println!("session_id={session_id}");
```

---

## Error handling

| Error type | Restate behavior | Our mapping |
|------------|------------------|-------------|
| Transient HTTP 503 | Retry `ctx.run` | Default retry policy |
| Bad JSON from LLM | `TerminalError` | Stop retries; set `TaskStatus::Failed` |
| Permission denied | `TerminalError` | User-facing message in state |

```rust
use restate_sdk::errors::TerminalError;
return Err(TerminalError::new("model returned invalid plan JSON").into());
```

---

## Tests

| Test | Type |
|------|------|
| `task_state_serde` | Unit |
| `handler_integration` | Restate testcontainer or manual docker |
| `replay_skips_llm` | Kill process after turn 1; verify 1 catalog call |

Restate provides [tour examples in Rust](https://github.com/restatedev/examples/tree/main/rust) — use `basics/p0_durable_execution.rs` as reference.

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
| Non-determinism in handler | Only non-determinism inside `ctx.run`; no `SystemTime::now()` outside |
| Large state in K/V | Store bulky artifacts on disk; K/V holds references only |
| VO deadlock on self-call | Never call exclusive handler from same object |

## Next phase

→ [phase-04-subagents.md](phase-04-subagents.md)
