# Phase 5 — Planner & Judge Services (Eval Loop)

**Depends on:** [Phase 4](phase-04-subagents.md)  
**Blocks:** Phase 6 (optional coupling)  
**Estimated effort:** 3–4 days

## Goals

Implement **Planner / Executor / Judge** separation — harness standard #10. The generating agent must not grade its own work.

## Acceptance criteria

- [ ] `Planner` service produces structured `TaskPlan` from user goal
- [ ] `Judge` service evaluates work before session marks `Done`
- [ ] Planner uses capable model; Judge uses same or different model (configurable)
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
    pub success_criteria: String,
}

#[derive(Serialize, Deserialize, Clone, JsonSchema)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub agent_type: String,
    pub depends_on: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum JudgeVerdict {
    Approve { summary: String },
    Revise { feedback: String, focus_steps: Vec<String> },
    Reject { reason: String },
}
```

Use `schemars` + `response_format: json_object` for planner output (Phase 1 `chat_structured`).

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
    let prompt = include_str!("../../../config/prompts/planner.md");
    let request = ChatRequest {
        model: req.model.unwrap_or_else(default_planner_model),
        messages: vec![
            system(prompt),
            user(format!("Goal: {}\n\nContext: {}", req.goal, req.context.unwrap_or_default())),
        ],
        response_format: Some(ResponseFormat::json_schema(TaskPlan::schema())),
        ..Default::default()
    };

    let plan = ctx
        .run(|| gateway.chat_structured::<TaskPlan>(request))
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
    pub success_criteria: String,
    pub plan: TaskPlan,
    pub results: HashMap<String, SubagentReport>,  // step_id -> report
    pub final_synthesis: Option<String>,
}
```

### Judge has **no tools** — pure LLM evaluation

```yaml
# config/agents.yaml addition
agents:
  judge:
    description: "Evaluate task completion against criteria"
    tools:
      allow: []
    max_turns: 1
```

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

DR docs: [different gateway models per node](https://docs.datarobot.com/latest/en/docs/agentic-ai/agentic-develop/agentic-llm-providers-metadata.html)

```yaml
# config/models.yaml
defaults:
  planner: "datarobot/anthropic/claude-sonnet-4-5-20250929"
  judge: "datarobot/anthropic/claude-sonnet-4-5-20250929"
  worker: "datarobot/azure/gpt-5-mini-2025-08-07"
```

---

## Session flow (updated)

```
1. Planner.plan(goal) -> TaskPlan
2. For each step wave (Phase 6): Worker.execute
3. Synthesize results (ctx.run LLM)
4. Judge.evaluate -> Approve | Revise | Reject
5. If Revise: goto 1 or 2 with feedback
6. Done
```

---

## Tests

| Test | Description |
|------|-------------|
| `plan_json_schema_valid` | Mock LLM returns valid TaskPlan |
| `plan_rejects_unknown_agent` | validate_plan errors |
| `judge_revise_loops_max_3` | 4th revise → Failed |
| `judge_approve_sets_done` | Status transition |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Planner JSON malformed | `TerminalError` after retries; surface to user |
| Judge too lenient | Explicit rubric in prompt; few-shot examples in planner.md |
| Extra LLM cost | Judge only once per wave, not per tool call |

## Next phase

→ [phase-06-parallel-dag.md](phase-06-parallel-dag.md)
