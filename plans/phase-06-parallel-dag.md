# Phase 6 — Parallel DAG Execution & Artifact Store

**Depends on:** [Phase 4](phase-04-subagents.md), [Phase 5](phase-05-planner-judge.md)  
**Blocks:** none (enhances orchestration)  
**Estimated effort:** 4–5 days

## Goals

Execute independent plan steps **in parallel** (Cursor `/multitask`, Claude parallel fan-out) with DAG dependency resolution. Complete the 6-stage **ContextPipeline** and durable **artifact filesystem**.

## Acceptance criteria

- [ ] `PlanExecutor` groups steps into topological waves
- [ ] Steps in same wave dispatched concurrently via Restate, capped at `max_parallel_workers`
- [ ] Failed step retries independently; successful results preserved in journal; one failure does not abort the wave
- [ ] Parallel **writing** steps run in `Isolated` workspaces (git worktree per step) and are merged by the parent; conflicts surface as a revise/repair step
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
| 4 | **LLM compaction** at ≥85% (`ctx.run`, structured summary — [spec §6.2](agent-loop-spec.md)) |
| 5 | **Handoff reset** after repeated compaction / hard limit |
| 6 | Skill bodies loaded on demand via `load_skill` (index already in the static system prompt) |

Stages 1–3 in Phase 2; 4–6 here. System prompt assembly happens **once per session** (Phase 2), not per turn — dynamic content goes in the tail reminder so the prompt cache survives.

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
        parent: &LoopState,
        max_parallel: usize,
    ) -> Result<BTreeMap<String, SubagentReport>, HandlerError> {
        let parallel_writers = wave.iter().filter(|s| s.writes).count() > 1;
        let mut results = BTreeMap::new();
        for chunk in wave.chunks(max_parallel) {             // concurrency cap (gateway rate limits)
            let mut handles = Vec::new();
            for step in chunk {
                let mode = match (step.writes, parallel_writers) {
                    (false, _) => WorkspaceMode::SharedReadOnly,
                    (true, false) => WorkspaceMode::Shared,
                    (true, true) => WorkspaceMode::Isolated,  // worktree per step
                };
                let handoff = build_handoff(ctx, step, parent, mode)?;
                handles.push((step.id.clone(), ctx.service_client::<WorkerClient>().execute(Json(handoff)).call()));
            }
            for (id, h) in handles {
                let report = match h.await {
                    Ok(Json(r)) => r,
                    Err(e) => SubagentReport::failed(&id, e),  // keep going; Judge/repair handles it
                };
                results.insert(id, report);
            }
        }
        Ok(results)
    }
}
```

**Why not `handle.await?`:** `?` on the first failed worker aborts the whole wave and discards finished siblings' results from the parent's view; a failed report lets the parent re-run only that step.

**Why chunking, not a semaphore:** Restate handlers must be deterministic; fixed chunks over a deterministic step order replay identically. (A sliding window via `restate_sdk::select!` is a later optimization.)

### Parallel writers & merge

1. Parent commits the shared workspace (`git commit` in sandbox, `ctx.run`) → base SHA.
2. Each writing step gets `git worktree add /ws/{step_id} -b tl/{step_id} {base}` in its own sandbox.
3. After the wave, parent merges branches in plan order (`git merge --no-ff`), inside `ctx.run`.
4. Conflict → a `merge-repair` step (implement agent on the conflicted tree) before the next wave.

**Why:** two agents editing the same checkout concurrently clobber each other's files silently; Cursor's parallel agents and Claude Code's worktree pattern isolate writers the same way.

### Session integration

```rust
let waves = PlanExecutor::topological_waves(&plan)?;
let mut all_results = BTreeMap::new();

for wave in waves {
    let wave_results = PlanExecutor::execute_wave(&ctx, &wave, &st, limits.max_parallel_workers).await?;
    for (id, r) in &wave_results { ctx.set(&format!("step:{id}"), &Json(r.clone())); }  // per-step keys
    all_results.extend(wave_results);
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
async fn context_reset<R: AgentRuntime>(rt: &mut R, st: &mut LoopState) -> Result<(), HarnessError> {
    hooks.pre_compact(st).await?;                                   // Phase 11 flushes memory candidates
    let handoff: Handoff = rt.llm_structured("compact.handoff", handoff_request(st)).await?;
    rt.write_artifact("handoff.json", &handoff).await?;             // ctx.run inside the runtime

    // System prompt and tools stay unchanged (frozen); only history is replaced.
    st.replace_history(vec![
        Message::user(format!("<handoff>\n{}\n</handoff>\nContinue the task.", handoff.render())),
    ]);
    st.todos = handoff.todos;
    Ok(())
}
```

`replace_history` bumps `history_head` and clears old `msg:*` keys in the Restate runtime, so state size drops with the window.

**Why:** Clean window + durable artifact = recovery point across days-long tasks.

---

## Synthesis step (between waves or at end)

```rust
let synthesis = rt.llm("synthesize.wave.{n}", ModelRequest {
    system: prompts.synthesizer.clone(),
    messages: vec![Message::user(render_results(goal, &all_results))],  // BTreeMap → stable order
    ..ModelRequest::default_for(&models.resolve("summarizer")?)
}).await?;
```

Feeds Judge (Phase 5) and parent context.

---

## `write_todos` tool

LangChain Deep Agents pattern — planner writes todos; executor checks them off:

Implemented in Phase 2 as a core tool. Todos live in `LoopStateHeader.todos` (and `artifacts/{session}/todos.json` for humans) and are rendered into the **tail reminder** each turn, not the system prompt.

Helps long-horizon task tracking without bloating chat history.

---

## Tests

| Test | Description |
|------|-------------|
| `topological_waves_diamond` | A→B,C→D produces 3 waves |
| `cycle_detection` | Circular depends_on → error |
| `parallel_wave_mock` | 3 workers called; 1 fails → others' results kept, retry only failed |
| `wave_respects_max_parallel` | 6 steps, cap 4 → 2 chunks |
| `parallel_writers_isolated` | 2 writing steps → separate worktrees, merged in plan order |
| `merge_conflict_triggers_repair` | Conflicting edits → repair step scheduled |
| `handoff_reset_clears_messages` | Message vec shortened |
| `artifact_write_read_roundtrip` | FS store |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Parallel workers overload CommandCode gateway | `max_parallel_workers` config (default 4) |
| DAG plan invalid | Planner validation + Judge revise |
| Disk fill | Artifact TTL cleanup job (Phase 8) |

## Next phase

→ [phase-07-mcp.md](phase-07-mcp.md)
