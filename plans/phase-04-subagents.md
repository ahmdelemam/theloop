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
- [ ] Tool allowlists enforced (explore agent cannot `write_file`)
- [ ] Subagent invocation journaled as Restate service call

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
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SubagentReport {
    pub subagent_id: String,
    pub agent_type: String,
    pub status: SubagentStatus,    // Success | Failed | Cancelled
    pub summary: String,           // max report_max_tokens
    pub artifacts: Vec<ArtifactRef>,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ArtifactRef {
    pub path: String,
    pub description: String,
}
```

**Why `context_summary` not full history:** Context firewall — child gets goal slice + prior results summary, not parent's raw tool logs.

---

## `config/agents.yaml`

```yaml
agents:
  explore:
    description: "Read-only codebase exploration"
    model: null  # null = inherit parent model
    system_prompt_file: config/prompts/explore.md
    tools:
      allow: [read_file, glob_search, grep, list_skills, load_skill]
      deny: [write_file, shell, spawn_subagent]
    max_turns: 20
    report_max_tokens: 2000

  implement:
    description: "Write and edit code in session workspace"
    tools:
      allow: [read_file, write_file, glob_search, grep, shell, write_todos]
      deny: [spawn_subagent]  # prevent unbounded recursion in v1
    max_turns: 40
    sandbox:
      workspace: true

  general:
    description: "General-purpose worker"
    tools:
      allow: [read_file, write_file, glob_search, grep, shell, write_todos, read_scratchpad]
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
async fn execute(&self, ctx: Context<'_>, handoff: SubagentHandoff) -> Result<SubagentReport, HandlerError> {
    let config = AgentConfig::load("config/agents.yaml")?;
    let agent_def = config.get(&handoff.agent_type)?;

    let sandbox = ExecutionSandbox::for_subagent(&handoff.parent_session_id, &handoff.subagent_id)?;
    let permissions = config.permissions_for(&handoff.agent_type);
    let registry = ToolRegistry::for_agent(agent_def, sandbox);  // no spawn_subagent for v1

    let system_prompt = format!(
        "{}\n\n## Task\n{}\n\n## Context from parent\n{}",
        load_prompt_file(&agent_def.system_prompt_file)?,
        handoff.task,
        handoff.context_summary,
    );

    let mut session = SessionState::new_subagent(&handoff);
    let outcome = run_query_loop_durable(&ctx, &registry, &permissions, system_prompt, &mut session).await?;

    let summary = ctx
        .run(|| summarize_report(&outcome, agent_def.report_max_tokens))
        .await?;

    Ok(SubagentReport {
        subagent_id: handoff.subagent_id,
        agent_type: handoff.agent_type,
        status: SubagentStatus::Success,
        summary,
        artifacts: collect_artifacts(&sandbox),
        error: None,
    })
}
```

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
async fn spawn_subagent(ctx: &ObjectContext<'_>, args: SpawnArgs) -> Result<ToolResult, ToolError> {
    let handoff = SubagentHandoff {
        parent_session_id: ctx.key().to_string(),
        subagent_id: ctx.rand_uuid().to_string(),
        agent_type: args.agent_type,
        task: args.task,
        context_summary: build_handoff_summary(&state)?,
        artifacts: list_relevant_artifacts(&state)?,
    };

    let report = ctx
        .service_client::<WorkerClient>()
        .execute(handoff)
        .call()
        .await?;

    Ok(ToolResult::text(report.summary))
}
```

**Why service call not nested loop in-process:** Durable RPC boundary; independent retry; future: scale workers on separate nodes.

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
- Only `general` parent session can spawn
- Max spawn depth: 1 (enforced in tool — reject if `parent_session_id` contains subagent marker)

Phase 6 may allow explore → spawn for parallel research.

---

## Tests

| Test | Asserts |
|------|---------|
| `explore_cannot_write` | write_file denied by permissions |
| `handoff_excludes_parent_tools` | Child messages don't contain parent tool dumps |
| `report_respects_max_tokens` | Summary truncated |
| `worker_service_call_journaled` | Integration: replay doesn't re-spawn |

---

## Risks

| Risk | Mitigation |
|------|------------|
| Subagent cost explosion | max_turns per agent; spawn depth limit |
| Summary loses critical detail | Artifact refs in report; parent can read_file artifacts |
| YAML tool name typos | Validate against ToolRegistry at startup |

## Next phase

→ [phase-05-planner-judge.md](phase-05-planner-judge.md)
