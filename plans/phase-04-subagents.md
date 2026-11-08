# Phase 4 — Subagent Spawning & Context Firewalls

**Depends on:** [Phase 3](phase-03-restate-session.md)  
**Blocks:** Phase 5, 6  
**Estimated effort:** 5–6 days

## Goals

Implement the **Agent tool** pattern from Claude Code and Cursor: parent delegates to isolated subagents via durable Restate RPC; only condensed summaries return to parent context.

## Acceptance criteria

- [ ] `spawn_subagent` tool registered in main `ToolRegistry`
- [ ] `Worker` Restate service with `execute(SubagentHandoff) -> SubagentReport`
- [ ] Subagent runs own `QueryLoop` with restricted tools per `config/agents.yaml`
- [ ] Parent receives summary ≤ `report_max_tokens` (default 2000)
- [ ] Tool allowlists enforced (explore agent cannot `write_file`); effective policy = parent ∩ agent YAML
- [ ] Subagent invocation journaled as Restate service call; `spawn_subagent` is a `ToolKind::Durable` tool executed by the runtime (never inside `ctx.run`)
- [ ] Handoff carries `depth` and `budget_remaining`; child usage deducted from parent
- [ ] Child failures return a `SubagentReport { status: Failed }` tool result, not a parent crash
- [ ] Cancelling the parent cancels in-flight children (Restate propagation) and their sandboxes are cleaned up

---

## Research summary

### Claude Code subagent model

From [Claude Code architecture analysis](https://www.1wkm.com/posts/claude-code-source-architecture-analysis/) and [subagent guide](https://hidekazu-konishi.com/entry/claude_code_subagents_and_orchestration_guide.html):

1. **`AgentTool`** — model invokes `Agent` tool with prompt + optional agent type
2. **`runAgent.ts`** — constructs isolated runtime: fresh context, permission overrides, MCP subset
3. **Child runs full query loop** in isolation
4. **Parent receives summary only** (~1–2K tokens) — prevents context bloat

Key rule: **`tools` allowlist** — omitting `tools` in Claude means "all tools" (dangerous). We default to **explicit allowlists**.

### Cursor parallel subagents

Cursor 3.2 `/multitask` parallelizes independent subagent work across a fleet. Phase 6 adds parallel dispatch; Phase 4 implements single subagent spawn.

### OpenAI Agents SDK: agents-as-tools

```python
manager = Agent(
    tools=[specialist.as_tool(name="run_specialist")],
)
```

Same pattern: manager keeps control; specialist handles bounded subtask.

Reference: [OpenAI Agents orchestration](https://openai.github.io/openai-agents-python/)

### Restate remote agents

Subagents as separate Restate services = [remote agents pattern](https://docs.restate.dev/ai/patterns/remote-agents):
- Scale workers independently
- Journal records parent → child RPC
- Child crash retries without re-running parent LLM steps

---

## Types (`the-loop-types`)

```rust
#[derive(Serialize, Deserialize, Clone)]
pub struct SubagentHandoff {
    pub parent_session_id: String,
    pub subagent_id: String,       // uuid for this invocation
    pub agent_type: String,        // "explore" | "implement" | "judge"
    pub task: String,              // delegated prompt
    pub context_summary: String,   // compressed parent context
    pub artifacts: Vec<ArtifactRef>,
    pub depth: u32,                // parent depth + 1; reject if > max_spawn_depth
    pub budget_remaining: Budget,  // tokens / cost / turns the child may use
    pub parent_policy: PermissionPolicySnapshot, // child effective policy = parent ∩ agent YAML
    pub workspace: WorkspaceMode,  // SharedReadOnly | Shared | Isolated (see below)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SubagentReport {
    pub subagent_id: String,
    pub agent_type: String,
    pub status: SubagentStatus,    // Success | Incomplete | Failed | Cancelled
    pub summary: String,           // max report_max_tokens
    pub artifacts: Vec<ArtifactRef>,
    pub files_changed: Vec<String>,// lets parent verify / review without reading the transcript
    pub usage: Usage,              // deducted from parent budget
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ArtifactRef {
    pub path: String,
    pub description: String,
}
```

**Why `context_summary` not full history:** Context firewall — child gets goal slice + prior results summary, not parent's raw tool logs.

**Why `depth` field (not a marker in the id):** explicit, typed, and checked in one place; string markers are easy to forge or forget.

### Workspace sharing

| Mode | Used by | Sandbox |
|------|---------|---------|
| `SharedReadOnly` | `explore` | Parent's container/volume; write tools not in allowlist |
| `Shared` | single `implement` child (sequential) | Parent's container/volume — child edits are visible to parent immediately |
| `Isolated` | parallel writers (Phase 6) | New container on a **git worktree/branch** of the parent workspace; merged back by parent |

Child never destroys a `Shared*` sandbox; it destroys its own `Isolated` sandbox (in `ctx.run`) before returning.

---

## `config/agents.yaml`

```yaml
agents:
  explore:
    description: "Read-only codebase exploration"   # shown to the parent model in spawn_subagent schema
    model: fast  # alias/role from config/models.yaml; null = inherit parent model
    system_prompt_file: config/prompts/explore.md
    workspace: shared_read_only
    tools:
      allow: [read_file, glob_search, grep, load_skill]
      deny: [write_file, edit_file, shell, spawn_subagent]
    max_turns: 20
    report_max_tokens: 2000

  implement:
    description: "Write and edit code in session workspace"
    tools:
      allow: [read_file, edit_file, write_file, glob_search, grep, shell, write_todos, load_skill]
      deny: [spawn_subagent]  # prevent unbounded recursion in v1
    max_turns: 40
    sandbox:
      workspace: true

  general:
    description: "General-purpose worker"
    tools:
      allow: [read_file, edit_file, write_file, glob_search, grep, shell, write_todos, load_skill, read_scratchpad]
    max_turns: 30
```

### Agent config loader

```rust
pub struct AgentConfig {
    pub agents: HashMap<String, AgentDefinition>,
}

impl AgentConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError>;
    pub fn permissions_for(&self, agent_type: &str) -> PermissionPolicy;
}
```

---

## `Worker` Restate service

```rust
#[restate_sdk::service]
pub trait Worker {
    async fn execute(handoff: SubagentHandoff) -> Result<SubagentReport, HandlerError>;
}
```

### `execute` handler

```rust
async fn execute(&self, ctx: Context<'_>, Json(handoff): Json<SubagentHandoff>) -> Result<Json<SubagentReport>, HandlerError> {
    let agent_def = self.app.agents.get(&handoff.agent_type)?;           // loaded + validated at startup
    if handoff.depth > self.app.limits.max_spawn_depth {
        return Err(TerminalError::new("max spawn depth exceeded").into());
    }

    let sandbox = match handoff.workspace {
        WorkspaceMode::Isolated => ensure_sandbox(&ctx, &self.app, &handoff.subagent_id).await?, // ctx.run, idempotent
        _ => self.app.sandbox_for_session(&handoff.parent_session_id),   // attach to parent's
    };
    let policy = agent_def.policy().intersect(&handoff.parent_policy);

    // Static system prompt (cache-friendly); task + parent context go in the first user message.
    let mut st = LoopState::new_subagent(&handoff, agent_def, sandbox, policy);
    st.push_user(format!("## Task\n{}\n\n## Context from parent\n{}", handoff.task, handoff.context_summary));

    let mut rt = WorkerRuntime::new(&ctx, self.app.clone(), handoff.budget_remaining.clone());
    let outcome = self.app.query_loop_for(agent_def).drive(&mut rt, &mut st).await;

    let report = build_report(&ctx, &self.app, &handoff, &st, outcome, agent_def.report_max_tokens).await?; // summary via ctx.run
    if handoff.workspace == WorkspaceMode::Isolated && !keep_for_merge(&report) {
        destroy_sandbox(&ctx, &self.app, &handoff.subagent_id).await?;
    }
    Ok(Json(report))    // Failed/Incomplete are reports, not handler errors
}
```

**Why `Worker` never yields segments:** subagents are bounded (`max_turns` ≤ 40) so a single invocation is fine; `WorkerRuntime::should_yield` returns false. If subagents grow long-running, promote them to their own Virtual Object keyed by `subagent_id`.

---

## `spawn_subagent` tool (parent)

```rust
// Tool schema presented to parent LLM
{
  "name": "spawn_subagent",
  "description": "Delegate a subtask to a specialist agent. Returns a summary only.",
  "parameters": {
    "type": "object",
    "properties": {
      "agent_type": { "enum": ["explore", "implement", "general"] },
      "task": { "type": "string" },
    },
    "required": ["agent_type", "task"]
  }
}
```

### Execution in parent handler

```rust
// RestateRuntime::spawn_subagent — called by the loop for ToolKind::Durable "spawn_subagent"
async fn spawn_subagent(&mut self, handoff: SubagentHandoff) -> Result<SubagentReport, HarnessError> {
    self.emit(AgentEvent::SubagentStarted { subagent_id: handoff.subagent_id.clone(), agent_type: handoff.agent_type.clone() });
    let report = self.ctx
        .service_client::<WorkerClient>()
        .execute(Json(handoff))
        .call()
        .await
        .map(|Json(r)| r)?;
    self.budget.deduct(&report.usage);
    Ok(report)
}

// The loop builds the handoff (subagent_id from rt.uuid(), depth = st.depth + 1,
// budget_remaining = st.budget.remaining(), context_summary = build_handoff_summary(st))
// and renders the report as the tool result:
//   "status: success\nfiles_changed: [...]\n\n<summary>\n\nartifacts: [...]"
```

**Why service call not nested loop in-process:** Durable RPC boundary; independent retry; cancellation propagates parent → child; future: scale workers on separate nodes.

**Why `spawn_subagent` is never inside `ctx.run`:** Restate forbids context calls inside a run closure; that is why the tool is `ToolKind::Durable` and dispatched by the runtime ([spec §5.1](agent-loop-spec.md)).

---

## Summary compression

After subagent completes, optionally use LLM to compress (inside Worker's `ctx.run`):

```rust
async fn summarize_report(outcome: &RunOutcome, max_tokens: usize) -> String {
    // If outcome.final_answer.len() < max_tokens * 4: return as-is
    // Else: LLM summarize with "Return bullet summary, max N tokens"
}
```

Matches Claude's 1–2K token return discipline.

---

## Recursion policy (v1)

- `implement` and `explore` **deny** `spawn_subagent`
- Only the **main session agent** can spawn (`general` as a *child* also denies `spawn_subagent` in v1)
- Max spawn depth: 1 (`handoff.depth` checked in `Worker::execute` and in the tool before calling)
- Max concurrent children per session: `limits.max_parallel_workers` (Phase 6)

Phase 6 may allow explore → spawn for parallel research.

---

## Tests

| Test | Asserts |
|------|---------|
| `explore_cannot_write` | write_file denied by permissions |
| `child_cannot_exceed_parent_policy` | Parent denies `shell` → child with `shell` in YAML still denied |
| `handoff_excludes_parent_tools` | Child messages don't contain parent tool dumps |
| `report_respects_max_tokens` | Summary truncated |
| `child_failure_is_tool_result` | Worker failure → parent sees `status: failed`, loop continues |
| `budget_deducted` | Child usage reduces parent remaining budget |
| `depth_limit_enforced` | depth 2 rejected |
| `worker_service_call_journaled` | Integration: replay doesn't re-spawn |
| `cancel_propagates_to_child` | Cancel parent → child invocation cancelled, isolated sandbox destroyed |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Subagent cost explosion | max_turns per agent; spawn depth limit |
| Summary loses critical detail | Artifact refs in report; parent can read_file artifacts |
| YAML tool name typos | Validate against ToolRegistry at startup |

## Next phase

→ [phase-05-planner-judge.md](phase-05-planner-judge.md)
