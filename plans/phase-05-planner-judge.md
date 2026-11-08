# Phase 5 — Planner & Judge Services (Eval Loop)

**Depends on:** [Phase 4](phase-04-subagents.md)  
**Blocks:** Phase 6 (optional coupling)  
**Estimated effort:** 3–4 days

## Goals

Implement **Planner / Executor / Judge** separation — harness standard #10. The generating agent must not grade its own work.

## Acceptance criteria

- [ ] Session mode routing: `direct` (single loop, default) vs `orchestrated` (plan → workers → judge)
- [ ] `Planner` service produces structured `TaskPlan` from user goal (strict JSON schema)
- [ ] Verification runs **deterministic checks first** (tests, lint, build from plan `checks`), then the `Judge`
- [ ] `Judge` gets read-only tools to inspect evidence (diffs, files, check output) — it does not grade from summaries alone
- [ ] Planner uses capable model; Judge model configurable (prefer a different family than workers)
- [ ] Judge can return `Revise { feedback }` causing re-plan or re-execute
- [ ] Max judge iterations guardrail (default 3)

---

## Research summary

### Why separate planner and judge?

From [Agentic Harness Engineering](https://www.innobu.com/en/agentic-harness-engineering.html):

> "Agents reliably skew positive when grading their own work."

Production harnesses use:
- **Planner** — breaks goal into steps (large model, structured output)
- **Executor** — runs steps (workers, tools) — our Session + Worker from Phases 3–4
- **Judge** — evaluates against rubric; approves or requests revision

LangChain Deep Agents: `write_todos` for planning. OpenAI Deep Research: planner → parallel researchers → writer. We add explicit **Judge** gate before completion.

### When to orchestrate (mode routing)

Anthropic's "Building effective agents" guidance: start with the simplest pattern that works. A single loop with `write_todos` handles most coding tasks well; orchestration adds latency and cost and only pays off for broad, parallelizable work.

| Mode | Selected when | Flow |
|------|---------------|------|
| `direct` (default) | Normal requests | Main agent loop (Phase 2/3) with `write_todos`, optional `spawn_subagent`, `Stop` hook runs deterministic checks |
| `orchestrated` | `--mode orchestrated`, agent config, or the main agent calls `escalate_to_plan(reason)` | Planner → waves (Phase 6) → synthesis → verify → Judge |

**Why default `direct`:** per-step planners on simple tasks waste tokens and often perform worse than one capable agent with good tools.

### Verification order (cheap and objective first)

1. **Deterministic checks** from `TaskPlan.checks` / agent config (e.g. `cargo test`, `cargo clippy -D warnings`) executed in the sandbox — pass/fail is not up to an LLM.
2. **Judge LLM** with read-only tools (`read_file`, `grep`, `git_diff`) and the check outputs — evaluates rubric items checks can't cover (requirements met, no scope creep).

"Agents skew positive when grading their own work" applies to judges reading only the worker's summary too — the judge must look at evidence.

### Restate orchestrator-worker pattern

Official pattern: [Orchestrator-Worker](https://docs.restate.dev/ai/patterns/workflow-orchestrator)

1. Orchestrator LLM creates plan (durable `ctx.run`)
2. Dispatch workers in parallel (Phase 6)
3. Combine results (durable `ctx.run`)
4. **Our addition:** Judge step before return

---

## Types

```rust
#[derive(Serialize, Deserialize, Clone, JsonSchema)]
pub struct TaskPlan {
    pub steps: Vec<PlanStep>,
    pub success_criteria: Vec<String>,   // rubric items, individually gradable
    pub checks: Vec<String>,             // deterministic commands, e.g. "cargo test -p parser"
}

#[derive(Serialize, Deserialize, Clone, JsonSchema)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub agent_type: String,
    pub depends_on: Vec<String>,
    pub writes: bool,                    // drives workspace mode in Phase 6 (Isolated if parallel writer)
}

#[derive(Serialize, Deserialize, Clone, JsonSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum JudgeVerdict {
    Approve { summary: String },
    Revise { feedback: String, focus_steps: Vec<String> },
    Reject { reason: String },
}
```

Use `schemars` + strict `json_schema` response format via Phase 1 `complete_structured`. **Why `#[serde(tag = "verdict")]`:** internally-tagged enums produce a flat JSON object schema that strict structured-output modes accept; serde's default externally-tagged form often does not.

---

## `Planner` service

```rust
#[restate_sdk::service]
pub trait Planner {
    async fn plan(req: PlanRequest) -> Result<TaskPlan, HandlerError>;
}

pub struct PlanRequest {
    pub goal: String,
    pub model: Option<String>,
    pub context: Option<String>,  // prior attempt feedback on revise
}
```

### Implementation

```rust
async fn plan(&self, ctx: Context<'_>, req: PlanRequest) -> Result<TaskPlan, HandlerError> {
    let prompt = self.app.prompts.get("planner")?;            // loaded from config/prompts at startup
    let model = self.app.models.resolve(req.model.as_deref().unwrap_or("planner"))?;
    let request = ModelRequest {
        model: model.id.clone(),
        system: prompt,
        messages: vec![Message::user(format!("Goal: {}\n\nContext: {}", req.goal, req.context.unwrap_or_default()))],
        ..ModelRequest::default_for(&model)
    };

    let plan = ctx
        .run(|| complete_structured::<TaskPlan>(&*provider, &model.caps, request))
        .name("planner.plan")
        .await?;

    // Validate: no empty steps, valid agent_types, acyclic depends_on
    validate_plan(&plan)?;

    Ok(plan)
}
```

### Planner prompt (`config/prompts/planner.md`)

Instruct model to:
- Produce 2–8 steps
- Assign `agent_type` from allowed set
- Include `success_criteria` rubric for Judge
- Prefer parallelizable steps where possible

---

## `Judge` service

```rust
#[restate_sdk::service]
pub trait Judge {
    async fn evaluate(req: JudgeRequest) -> Result<JudgeVerdict, HandlerError>;
}

pub struct JudgeRequest {
    pub goal: String,
    pub success_criteria: Vec<String>,
    pub plan: TaskPlan,
    pub results: BTreeMap<String, SubagentReport>,  // step_id -> report (ordered: deterministic prompt)
    pub check_results: Vec<CheckResult>,
    pub final_synthesis: Option<String>,
}
```

### Judge has **read-only tools** — evaluates evidence, not claims

```yaml
# config/agents.yaml addition
agents:
  judge:
    description: "Evaluate task completion against criteria"
    model: judge
    workspace: shared_read_only
    tools:
      allow: [read_file, grep, glob_search, git_diff]
    max_turns: 8
    final_output: JudgeVerdict   # loop ends when the model returns a schema-valid verdict
```

`JudgeRequest` also carries `check_results: Vec<CheckResult { command, exit_code, output_tail }>` from the deterministic verification step. A failing check yields `Revise` without spending a judge call.

### Verdict handling in Session `run`

```rust
let verdict = ctx.service_client::<JudgeClient>().evaluate(judge_req).call().await?;

match verdict {
    JudgeVerdict::Approve { summary } => {
        state.status = TaskStatus::Done;
        state.final_answer = Some(summary);
    }
    JudgeVerdict::Revise { feedback, .. } if judge_iterations < MAX => {
        judge_iterations += 1;
        // Re-plan or re-run failed steps only
        continue;
    }
    JudgeVerdict::Reject { reason } => {
        state.status = TaskStatus::Failed;
        state.error = Some(reason);
    }
}
```

---

## Model routing

| Role | Model guidance | Why |
|------|----------------|-----|
| Planner | Claude Sonnet / GPT-5 class | Complex decomposition |
| Workers | Faster/cheaper per YAML | High volume tool turns |
| Judge | Same as planner or dedicated | Quality gate |

CommandCode gateway: the catalog (`GET /models`) lists 96 models with per-model capabilities and context lengths — pin one id per role from `the-loop models`.

Roles map to aliases in the single model registry `config/models.yaml` ([spec §12](agent-loop-spec.md)):

```yaml
roles:
  planner: sonnet
  judge: sonnet     # ideally a different family than `worker` to reduce self-preference bias
  worker: fast
```

---

## Session flow (updated)

```
direct mode (default):
  main loop → Stop hook runs checks → (fail: continue with check output) → Done

orchestrated mode:
1. Planner.plan(goal) -> TaskPlan
2. For each step wave (Phase 6): Worker.execute
3. Synthesize results (ctx.run LLM)
4. Run deterministic checks in sandbox
5. Judge.evaluate(evidence + check results) -> Approve | Revise | Reject
6. If Revise: re-run focus_steps (or re-plan) with feedback; max 3
7. Done
```

---

## Tests

| Test | Description |
|------|-------------|
| `plan_json_schema_valid` | Mock LLM returns valid TaskPlan |
| `plan_rejects_unknown_agent` | validate_plan errors |
| `judge_revise_loops_max_3` | 4th revise → Failed |
| `judge_approve_sets_done` | Status transition |
| `failing_check_skips_judge` | Check exit≠0 → Revise without judge LLM call |
| `direct_mode_default` | No planner call for a plain `submit` |
| `verdict_schema_strict` | `JudgeVerdict` schema accepted by strict structured output |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Planner JSON malformed | `TerminalError` after retries; surface to user |
| Judge too lenient | Explicit rubric in prompt; few-shot examples in planner.md |
| Extra LLM cost | Judge only once per wave, not per tool call |

## Next phase

→ [phase-06-parallel-dag.md](phase-06-parallel-dag.md)
