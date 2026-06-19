# Master Plan — the-loop Rust Agent Harness

> **Status:** Planning  
> **Stack:** Rust + Restate + **pluggable LLM providers** (DR Gateway default) + **pluggable sandboxes** (Docker default)  
> **Deploy:** GitOps (Flux) + **k3d** local cluster  
> **Interface:** CLI first (`serve | run | status | cancel | approve | models`)

Detailed per-phase plans: see [README.md](README.md).  
Extensibility design: [architecture-extensibility.md](architecture-extensibility.md).

---

## What we are building

**the-loop** is a **harness** — the runtime OS around the model. The model comes from a configurable **`LlmProvider`** (DataRobot LLM Gateway by default); the harness owns tool dispatch, **sandboxed execution**, subagent isolation, context budgets, permissions, durable state, hooks, and observability.

This matches how **Claude Code**, **Cursor**, and **OpenAI Agents SDK** are architected in 2026: the model is commodity; the harness determines reliability.

## Harness standard mapping

| Component | Claude / Cursor | the-loop |
|-----------|-----------------|----------|
| System prompt + skills | `AGENTS.md`, skills JIT | `AGENTS.md`, `config/skills/` |
| Tool registry | `assembleToolPool()`, MCP | `ToolRegistry` + `rmcp` |
| Sandbox | worktree, container sandbox | **`SandboxBackend`** — Docker default |
| Permissions | deny-first, subagent allowlists | `PermissionPolicy` + YAML |
| Memory & state | scratchpad, git checkpoints | Restate K/V (working) + **`MemoryStore`** (episodic/semantic) |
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

  subgraph ports [Pluggable Ports]
    LlmPort[LlmProvider trait]
    SandboxPort[SandboxBackend trait]
    MemoryPort[MemoryStore trait]
  end

  subgraph restate [Restate]
    SessionVO[Session VirtualObject]
    PlannerSvc[Planner Service]
    WorkerSvc[Worker Services]
    JudgeSvc[Judge Service]
  end

  subgraph adapters [Adapters config-selected]
    DR[DR Gateway]
    OAI[OpenAI compatible]
    Docker[Docker sandbox]
    PG[Postgres memory]
    MCP[MCP Servers]
  end

  CLI --> SessionVO
  SessionVO --> QueryLoop
  QueryLoop --> CtxPipe
  QueryLoop --> LlmPort
  ToolReg --> SandboxPort
  QueryLoop --> MemoryPort
  MemoryPort --> PG
  LlmPort --> DR
  LlmPort --> OAI
  SandboxPort --> Docker
  ToolReg --> WorkerSvc
  ToolReg --> MCP
```

## Why Rust + Restate + extensibility

| Choice | Rationale |
|--------|-----------|
| Rust | Harness is systems code: permissions, sandbox, hooks. Compile-time state machines, single binary, no GC pauses. |
| Restate | Durable journal for LLM/tool/subagent steps. Virtual Objects for per-session state. Awakeables for HITL. |
| **`LlmProvider` trait** | DR Gateway default; swap to OpenAI/Ollama/Azure via `config/llm.yaml` — no harness rewrite. |
| **`SandboxBackend` trait** | Docker default; extend to K8s Job / E2B / Modal via config — tools unchanged. |
| **`MemoryStore` trait** | Postgres+pgvector default; Mem0/Zep optional; JIT `recall` tools |
| **GitOps + k3d** | Same manifests local and prod; Flux reconciles git → cluster. |
| No LangGraph v1 | Restate provides outer durability; harness primitives match Claude/Cursor directly. |

## Crate layout

```
the-loop/
├── Cargo.toml
├── deploy/                 # GitOps: Kustomize + Flux (see phase-10)
├── config/
│   ├── llm.yaml
│   ├── sandbox.yaml
│   ├── memory.yaml
│   └── agents.yaml
├── crates/
│   ├── the-loop-cli/
│   ├── the-loop-harness/
│   ├── the-loop-restate/
│   ├── the-loop-llm/
│   ├── the-loop-sandbox/
│   ├── the-loop-memory/
│   └── the-loop-types/
└── plans/
```

## Phase index

| Phase | Doc | Deliverable |
|-------|-----|-------------|
| — | [architecture-extensibility.md](architecture-extensibility.md) | LLM + sandbox + memory traits |
| 0 | [phase-00-scaffold.md](phase-00-scaffold.md) | Workspace, compose, deploy/ skeleton |
| 1 | [phase-01-llm-providers.md](phase-01-llm-providers.md) | `LlmProvider` + DR + OpenAI adapters |
| 2 | [phase-02-harness-core.md](phase-02-harness-core.md) | QueryLoop + `SandboxBackend` |
| 3 | [phase-03-restate-session.md](phase-03-restate-session.md) | Session Virtual Object |
| 4 | [phase-04-subagents.md](phase-04-subagents.md) | Worker services, spawn tool |
| 5 | [phase-05-planner-judge.md](phase-05-planner-judge.md) | Planner + Judge |
| 6 | [phase-06-parallel-dag.md](phase-06-parallel-dag.md) | DAG waves, fan-out |
| 7 | [phase-07-mcp.md](phase-07-mcp.md) | MCP via rmcp |
| 8 | [phase-08-production.md](phase-08-production.md) | OTel, images, CI |
| 9 | [phase-09-hitl.md](phase-09-hitl.md) | Awakeables, approve/cancel |
| 10 | [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) | Flux + k3d local cluster |
| 11 | [phase-11-agent-memory.md](phase-11-agent-memory.md) | Tiered memory + `MemoryStore` |

## Dev vs integration paths

| Path | Tools | Why |
|------|-------|-----|
| **Fast dev** | `docker compose` + `cargo run -- serve` | Iterate on harness logic without k8s |
| **Integration** | `make cluster-up` (k3d + Flux) | Test GitOps manifests, sandbox in cluster |
| **Production** | Flux → cloud cluster | Same overlays as local |

## Deferred to v2

- HTTP API / web UI
- A2A protocol
- `KubernetesJobSandboxBackend` (trait ready in v1)
- Zep temporal graph (full validity windows — v1 uses Postgres `valid_until`)
- Restate Cloud

## Global risks

| Risk | Mitigation |
|------|------------|
| Restate Rust SDK churn | Pin version; compatibility table in README |
| LLM cost on replay | Always `ctx.run()` for provider calls |
| Docker.sock in k3d worker | Local overlay only; prod uses K8s sandbox backend |
| Context rot | Compaction + scratchpad handoff |
| Provider config errors | Validate at startup; fail fast with clear message |
