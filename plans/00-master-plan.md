# Master Plan — the-loop Rust Agent Harness

> **Status:** Planning  
> **Stack:** Rust + Restate + DataRobot LLM Gateway  
> **Interface:** CLI first (`serve | run | status | cancel | approve | models`)

Detailed per-phase plans: see [README.md](README.md).

---

## What we are building

**the-loop** is a **harness** — the runtime OS around the model. The model (via DR LLM Gateway) generates decisions; the harness owns tool dispatch, subagent isolation, context budgets, permissions, durable state, hooks, and observability.

This matches how **Claude Code**, **Cursor**, and **OpenAI Agents SDK** are architected in 2026: the model is commodity; the harness determines reliability.

## Harness standard mapping

| Component | Claude / Cursor | the-loop |
|-----------|-----------------|----------|
| System prompt + skills | `AGENTS.md`, skills JIT | `AGENTS.md`, `config/skills/` |
| Tool registry | `assembleToolPool()`, MCP | `ToolRegistry` + `rmcp` |
| Sandbox | worktree, shell sandbox | `ExecutionSandbox` per session |
| Permissions | deny-first, subagent allowlists | `PermissionPolicy` + YAML |
| Memory & state | scratchpad, git checkpoints | Restate K/V + `artifacts/` |
| Context management | compact → handoff reset | `ContextPipeline` |
| Subagents | Agent tool, summary return | `spawn_subagent` + Worker RPC |
| Hooks | 27 lifecycle events | `HookRegistry` trait |
| Observability | traces, journal | `tracing` + OTel + Restate UI |
| Eval loop | separate judge | `Judge` service |

**Orchestration pattern:** Supervisor + agents-as-tools (OpenAI) / Agent tool with context firewall (Claude). Parent keeps control; children return 1–2K token summaries.

## Architecture

```mermaid
flowchart TB
  subgraph harness [Harness Runtime Rust]
    CLI[CLI]
    QueryLoop[QueryLoop]
    CtxPipe[ContextPipeline]
    ToolReg[ToolRegistry]
    Hooks[HookRegistry]
    Perms[PermissionPolicy]
  end

  subgraph restate [Restate]
    SessionVO[Session VirtualObject]
    PlannerSvc[Planner Service]
    WorkerSvc[Worker Services]
    JudgeSvc[Judge Service]
  end

  subgraph external [External]
    DRGW[DR LLM Gateway]
    MCP[MCP Servers]
    FS[Artifact FS]
  end

  CLI --> SessionVO
  SessionVO --> QueryLoop
  QueryLoop --> CtxPipe --> DRGW
  QueryLoop --> ToolReg
  ToolReg --> WorkerSvc
  QueryLoop --> PlannerSvc
  QueryLoop --> JudgeSvc
  WorkerSvc --> DRGW
  ToolReg --> MCP
  SessionVO --> FS
```

## Why Rust + Restate

| Choice | Rationale |
|--------|-----------|
| Rust | Harness is systems code: permissions, sandbox, hooks. Compile-time state machines, single binary, no GC pauses on long sessions. |
| Restate | Durable journal for LLM/tool/subagent steps. Virtual Objects for per-session state. Awakeables for HITL. |
| DR LLM Gateway only | Org governance, OpenAI-compatible API, per-agent model routing from catalog. |
| No LangGraph v1 | Restate provides outer durability; we implement harness primitives directly (Claude/Cursor model). |

## Crate layout

```
the-loop/
├── Cargo.toml
├── crates/
│   ├── the-loop-cli/       # clap binary
│   ├── the-loop-harness/   # query loop, tools, context, hooks
│   ├── the-loop-restate/   # Restate services
│   ├── the-loop-llm/       # DR Gateway client
│   └── the-loop-types/     # shared types
├── config/agents.yaml
├── config/skills/
├── AGENTS.md
├── docker-compose.yml
└── plans/                  # this folder
```

## Phase index

| Phase | Doc | Deliverable |
|-------|-----|-------------|
| 0 | [phase-00-scaffold.md](phase-00-scaffold.md) | Workspace, Restate docker, ADRs |
| 1 | [phase-01-llm-gateway.md](phase-01-llm-gateway.md) | DR Gateway HTTP client |
| 2 | [phase-02-harness-core.md](phase-02-harness-core.md) | QueryLoop without Restate |
| 3 | [phase-03-restate-session.md](phase-03-restate-session.md) | Session Virtual Object |
| 4 | [phase-04-subagents.md](phase-04-subagents.md) | Worker services, spawn tool |
| 5 | [phase-05-planner-judge.md](phase-05-planner-judge.md) | Planner + Judge services |
| 6 | [phase-06-parallel-dag.md](phase-06-parallel-dag.md) | DAG waves, fan-out |
| 7 | [phase-07-mcp.md](phase-07-mcp.md) | MCP via rmcp |
| 8 | [phase-08-production.md](phase-08-production.md) | OTel, Docker, CI |
| 9 | [phase-09-hitl.md](phase-09-hitl.md) | Awakeables, approve/cancel |

## Deferred to v2

- HTTP API / web UI (Restate ingress is already HTTP)
- A2A agent-to-agent protocol (internal Restate RPC for now)
- Semantic memory (Mem0/Zep) — scratchpad + K/V sufficient for v1
- Restate Cloud (local docker first; same code paths)

## Global risks

| Risk | Mitigation |
|------|------------|
| Restate Rust SDK churn | Pin version; track [compatibility table](https://github.com/restatedev/sdk-rust) |
| DR Gateway cost on replay | Always `ctx.run()` for LLM calls |
| Context rot | Compaction pipeline + scratchpad handoff |
| Tool sprawl | ~12 built-in tools + explicit MCP; subagent allowlists |
