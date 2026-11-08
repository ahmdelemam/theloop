# Master Plan — the-loop Rust Agent Harness

> **Status:** Planning  
> **Stack:** Rust + Restate + **pluggable LLM providers** (CommandCode gateway default) + **pluggable sandboxes** (Docker default)  
> **Deploy:** GitOps (Flux) + **k3d** local cluster  
> **Interface:** CLI first (`serve | run | status | cancel | approve | models`)

Detailed per-phase plans: see [README.md](README.md).  
**Agent loop contract (normative):** [agent-loop-spec.md](agent-loop-spec.md).  
Extensibility design: [architecture-extensibility.md](architecture-extensibility.md).

---

## What we are building

**the-loop** is a **harness** — the runtime OS around the model. The model comes from a configurable **`LlmProvider`** (CommandCode gateway by default); the harness owns tool dispatch, **sandboxed execution**, subagent isolation, context budgets, permissions, durable state, hooks, and observability.

This matches how **Claude Code**, **Cursor**, and **OpenAI Agents SDK** are architected in 2026: the model is commodity; the harness determines reliability.

## Harness standard mapping

| Component | Claude / Cursor | the-loop |
|-----------|-----------------|----------|
| Agent loop | `while tool_use` master loop, errors as observations | `QueryLoop::drive` over `AgentRuntime` — [spec](agent-loop-spec.md) |
| System prompt + skills | `AGENTS.md`, Agent Skills (progressive disclosure) | `AGENTS.md`, `config/skills/*/SKILL.md`, `load_skill` |
| Tool registry | built-ins + MCP, tool annotations, tool search | `ToolRegistry` + `rmcp`, annotations, deferred loading |
| Sandbox | worktree, container sandbox | **`SandboxBackend`** — Docker default; worktrees for parallel writers |
| Permissions | modes + rules (allow/ask/deny) | `PermissionPolicy` (Allow/Deny/Ask, arg patterns) |
| Memory & state | scratchpad, git checkpoints | Restate K/V (working) + **`MemoryStore`** (episodic/semantic) |
| Context management | prompt caching, tool-result clearing, compaction | Cache-stable prefix + `ContextPipeline` |
| Subagents | Agent tool, summary return | `spawn_subagent` + Worker RPC, budget + depth |
| Hooks | PreToolUse / PostToolUse / Stop / PreCompact … | `HookRegistry` (6 events, modify/block/continue) |
| Human-in-the-loop | approval prompts | Awakeables via `Ask` decisions |
| Observability | traces, journal | `tracing` + OTel GenAI semconv + Restate UI |
| Eval loop | separate judge + offline evals | `Judge` service + [Phase 12](phase-12-evals.md) eval suite |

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
    CC[CommandCode gateway]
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
  LlmPort --> CC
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
| **`LlmProvider` trait** | CommandCode gateway default; swap to OpenAI/Ollama/Azure via `config/llm.yaml` — no harness rewrite. |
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
│   ├── llm.yaml            # provider endpoints
│   ├── models.yaml         # aliases, roles, caps, prices (single source)
│   ├── harness.yaml        # loop limits
│   ├── agents.yaml
│   ├── sandbox.yaml
│   ├── memory.yaml
│   ├── mcp.yaml
│   ├── prompts/
│   └── skills/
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
| — | [agent-loop-spec.md](agent-loop-spec.md) | **Normative loop contract** (messages, stop conditions, tools, caching, durability) |
| — | [architecture-extensibility.md](architecture-extensibility.md) | LLM + sandbox + memory traits |
| 0 | [phase-00-scaffold.md](phase-00-scaffold.md) | Workspace, compose, deploy/ skeleton |
| 1 | [phase-01-llm-providers.md](phase-01-llm-providers.md) | `LlmProvider` + CommandCode + OpenAI adapters |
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
| 12 | [phase-12-evals.md](phase-12-evals.md) | Record/replay, eval suites, regression gates |

## Dev vs integration paths

| Path | Tools | Why |
|------|-------|-----|
| **Fast dev** | `docker compose` + `cargo run -- serve` | Iterate on harness logic without k8s |
| **Integration** | `make cluster-up` (k3d + Flux) | Test GitOps manifests, sandbox in cluster |
| **Production** | Flux → cloud cluster | Same overlays as local |

## Deferred to v2

- HTTP API / web UI (event stream could follow the AG-UI protocol)
- Token-level streaming (adapter `on_delta` hook exists in v1; needs a side channel outside the journal)
- `OpenAiResponsesProvider` (v1.1) and `AnthropicMessagesProvider` — canonical messages already carry reasoning blocks
- A2A protocol
- `KubernetesJobSandboxBackend` (trait ready in v1)
- Zep temporal graph (full validity windows — v1 uses Postgres `valid_until`)
- Restate Cloud

## Global risks

| Risk | Mitigation |
|------|------------|
| Restate Rust SDK churn | Pin version; compatibility table in README; Phase 3 day-1 spike on `AgentRuntime` borrowing |
| LLM cost on replay | Always `ctx.run()` for provider calls |
| Journal / state growth on long runs | Per-turn state keys, output spill, segmented invocations ([spec §8–9](agent-loop-spec.md)) |
| Prompt cache misses (cost) | Byte-stable prefix; dynamic data only in tail reminder |
| Prompt injection via tools/MCP/memory | Untrusted-content rules, lethal-trifecta approvals, sandbox egress off ([spec §13](agent-loop-spec.md)) |
| Docker.sock in k3d worker | Local overlay only; prod uses K8s sandbox backend |
| Context rot | Tool-result clearing → compaction → handoff reset |
| Silent quality regressions | Phase 12 replay + live eval suites |
| Provider config errors | Validate at startup; fail fast with clear message |
