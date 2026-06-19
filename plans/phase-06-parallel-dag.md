# Phase 6 — Parallel DAG Execution & Artifact Store

**Depends on:** [Phase 4](phase-04-subagents.md), [Phase 5](phase-05-planner-judge.md)  
**Blocks:** none (enhances orchestration)  
**Estimated effort:** 4–5 days

## Goals

Execute independent plan steps **in parallel** (Cursor `/multitask`, Claude parallel fan-out) with DAG dependency resolution. Complete the 6-stage **ContextPipeline** and durable **artifact filesystem**.

## Acceptance criteria

- [ ] `PlanExecutor` groups steps into topological waves
- [ ] Steps in same wave dispatched concurrently via Restate
- [ ] Failed step retries independently; successful results preserved in journal
- [ ] Context pipeline stages 4–6: LLM summarize, skill injection, system prompt assembly
- [ ] Artifacts stored under `artifacts/{session_id}/` with refs in K/V state
- [ ] Scratchpad handoff reset when context exceeds hard limit

---

## Research summary

### Restate concurrent tasks

From [Concurrent Tasks](https://docs.restate.dev/develop/ts/concurrent-tasks) and [Restate 1.3 blog](https://www.restate.dev/blog/announcing-restate-1.3):

Start multiple operations without immediately awaiting:

```rust
let h1 = ctx.service_client::<WorkerClient>().execute(handoff1).call();
let h2 = ctx.service_client::<WorkerClient>().execute(handoff2).call();
let r1 = h1.await?;
let r2 = h2.await?;
```

Rust SDK supports concurrent `ctx.run` + service calls with `restate_sdk::select!` or collecting futures — journal records completion order deterministically.

**Recovery:** If crash after 2 of 4 workers complete, replay restores 2 results from journal, only runs remaining 2.

Reference: [Parallelizing work guide](https://docs.restate.dev/guides/parallelizing-work)

### Cursor `/multitask`

Cursor 3.2 treats user requests as work parallelized across subagent fleet. Our `PlanExecutor` wave model is the structured equivalent: only steps with satisfied `depends_on` run together.

### Context management (full pipeline)

Anthropic Mar 2026 guidance ([harness engineering](https://www.innobu.com/en/agentic-harness-engineering.html)): for very long tasks, **clean reset with handoff artifact** beats endless compaction.

| Stage | Action |
|-------|--------|
| 1 | Budget check |
| 2 | Microcompact old tool outputs |
| 3 | Scratchpad flush to disk |
| 4 | **LLM handoff summarize** (`ctx.run`) |
| 5 | Skill JIT injection |
| 6 | System prompt assembly (`AGENTS.md` + skill + scratchpad summary) |

Stages 1–3 in Phase 2; 4–6 here.

---

## `PlanExecutor`

```rust
pub struct PlanExecutor;

impl PlanExecutor {
    /// Returns waves of step IDs — each wave can run in parallel
    pub fn topological_waves(plan: &TaskPlan) -> Result<Vec<Vec<String>>, DagError> {
        // Kahn's algorithm on depends_on
    }

    pub async fn execute_wave(
        ctx: &ObjectContext<'_>,
        wave: &[PlanStep],
        parent_state: &TaskState,
    ) -> Result<HashMap<String, SubagentReport>, HandlerError> {
        let mut handles = Vec::new();
        for step in wave {
            let handoff = build_handoff(step, parent_state)?;
            let handle = ctx.service_client::<WorkerClient>().execute(handoff).call();
            handles.push((step.id.clone(), handle));
        }
        let mut results = HashMap::new();
        for (id, handle) in handles {
            results.insert(id, handle.await?);
        }
        Ok(results)
    }
}
```

### Session integration

```rust
let waves = PlanExecutor::topological_waves(&plan)?;
let mut all_results = HashMap::new();

for wave in waves {
    let wave_results = PlanExecutor::execute_wave(&ctx, &wave, &state).await?;
    all_results.extend(wave_results);
    ctx.set("step_results", &all_results).await?;
}
```

---

## Artifact store

### Layout

```
artifacts/
└── {session_id}/
    ├── scratchpad.md
    ├── workspace/          # sandbox writes
    ├── reports/
    │   └── {step_id}.md
    └── handoff.json        # context reset artifact
```

### `ArtifactStore` trait

```rust
pub trait ArtifactStore: Send + Sync {
    fn write(&self, session_id: &str, path: &str, content: &[u8]) -> Result<ArtifactRef>;
    fn read(&self, session_id: &str, path: &str) -> Result<Vec<u8>>;
    fn list(&self, session_id: &str) -> Result<Vec<ArtifactRef>>;
}
```

**Why filesystem + K/V refs:** Restate K/V has size limits; large tool outputs go to disk. K/V stores `ArtifactRef` list only.

Git-as-checkpoint (Anthropic recommendation) — optional v2: auto-commit workspace on major milestones.

---

## Context reset with handoff

When `estimate_tokens > hard_limit` (e.g. 200K):

```rust
async fn context_reset(ctx: &ObjectContext<'_>, state: &mut TaskState) -> Result<(), HarnessError> {
    let handoff = ctx.run(|| llm_create_handoff_summary(&state.messages)).await?;

    fs::write(
        artifacts_path(&state.session_id, "handoff.json"),
        serde_json::to_string(&handoff)?,
    )?;

    state.messages = vec![
        system("Continuing task. See handoff artifact."),
        user(handoff.summary),
    ];
    state.scratchpad = handoff.scratchpad_notes;

    Ok(())
}
```

**Why:** Clean window + durable artifact = recovery point across days-long tasks.

---

## Synthesis step (between waves or at end)

```rust
let synthesis = ctx.run(|| {
    gateway.chat_completions(ChatRequest {
        messages: vec![
            system("Combine worker results into coherent progress update."),
            user(format!("Goal: {}\nResults: {:?}", goal, all_results)),
        ],
        ..
    })
}).await?;
```

Feeds Judge (Phase 5) and parent context.

---

## `write_todos` tool

LangChain Deep Agents pattern — planner writes todos; executor checks them off:

```rust
// Persists to artifacts/{session}/todos.json
// Injected into context each turn
```

Helps long-horizon task tracking without bloating chat history.

---

## Tests

| Test | Description |
|------|-------------|
| `topological_waves_diamond` | A→B,C→D produces 3 waves |
| `cycle_detection` | Circular depends_on → error |
| `parallel_wave_mock` | 3 workers called; 1 fails → retry only failed |
| `handoff_reset_clears_messages` | Message vec shortened |
| `artifact_write_read_roundtrip` | FS store |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Parallel workers overload DR Gateway | `max_parallel_workers` config (default 4) |
| DAG plan invalid | Planner validation + Judge revise |
| Disk fill | Artifact TTL cleanup job (Phase 8) |

## Next phase

→ [phase-07-mcp.md](phase-07-mcp.md)
