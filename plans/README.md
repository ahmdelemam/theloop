# Implementation Plans — the-loop

This folder contains the **detailed, phase-by-phase implementation plans** for the-loop production agent harness.

## How to read these docs

1. Start with **[00-master-plan.md](00-master-plan.md)** for architecture and phase index.
2. Read **[agent-loop-spec.md](agent-loop-spec.md)** — the normative loop contract; it overrides phase docs on conflict.
3. Read **[architecture-extensibility.md](architecture-extensibility.md)** for pluggable LLM providers and sandboxes.
4. Implement phases **in order** — each phase builds on the previous.
5. Each phase doc includes goals, acceptance criteria, **why** we use each tool, research references, and risks.

## Phase dependency graph

```mermaid
flowchart LR
  P0[Phase 0 Scaffold] --> P1[Phase 1 LLM Providers]
  P1 --> P2[Phase 2 Harness + Sandbox]
  P2 --> P3[Phase 3 Restate]
  P3 --> P4[Phase 4 Subagents]
  P4 --> P5[Phase 5 Planner Judge]
  P4 --> P6[Phase 6 Parallel]
  P5 --> P6
  P2 --> P7[Phase 7 MCP]
  P3 --> P8[Phase 8 Production]
  P8 --> P10[Phase 10 GitOps k3d]
  P6 --> P11[Phase 11 Memory]
  P10 --> P11
  P3 --> P9[Phase 9 HITL]
  P8 --> P9
  P2 -.cassettes.-> P12[Phase 12 Evals]
  P5 --> P12
  P8 --> P12
```

## Key design principles

| Principle | Document |
|-----------|----------|
| One loop, errors as observations, cache-stable context, replay-safe effects | [agent-loop-spec.md](agent-loop-spec.md) |
| Pluggable LLM (`LlmProvider`) — DR Gateway default | [architecture-extensibility.md](architecture-extensibility.md), [phase-01-llm-providers.md](phase-01-llm-providers.md) |
| Pluggable sandbox (`SandboxBackend`) — Docker default | [architecture-extensibility.md](architecture-extensibility.md), [phase-02-harness-core.md](phase-02-harness-core.md) |
| Tiered agent memory (`MemoryStore`) — Postgres default | [phase-11-agent-memory.md](phase-11-agent-memory.md) |
| GitOps + k3d for local/production parity | [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) |

## Harness standard coverage

| # | Harness component | Primary phase |
|---|-------------------|---------------|
| 0 | Agent loop (turns, stop conditions, durability) | spec, 2, 3 |
| 1 | System prompt + skills | 0, 2 |
| 2 | Tool registry | 2, 7 |
| 3 | Sandbox | 2, 4, 6, 10 |
| 4 | Permission model | 2, 4, 9 |
| 5 | Memory & state | 3, 6, **11** |
| 6 | Context management | 2, 6 |
| 7 | Subagent orchestration | 4, 6 |
| 8 | Hooks | 2, 8 |
| 9 | Observability | 8 |
| 10 | Eval loop (Judge + offline evals) | 5, **12** |

## Phase index

| Phase | Document |
|-------|----------|
| — | [00-master-plan.md](00-master-plan.md) |
| — | [agent-loop-spec.md](agent-loop-spec.md) |
| — | [architecture-extensibility.md](architecture-extensibility.md) |
| 0 | [phase-00-scaffold.md](phase-00-scaffold.md) |
| 1 | [phase-01-llm-providers.md](phase-01-llm-providers.md) |
| 2 | [phase-02-harness-core.md](phase-02-harness-core.md) |
| 3 | [phase-03-restate-session.md](phase-03-restate-session.md) |
| 4 | [phase-04-subagents.md](phase-04-subagents.md) |
| 5 | [phase-05-planner-judge.md](phase-05-planner-judge.md) |
| 6 | [phase-06-parallel-dag.md](phase-06-parallel-dag.md) |
| 7 | [phase-07-mcp.md](phase-07-mcp.md) |
| 8 | [phase-08-production.md](phase-08-production.md) |
| 9 | [phase-09-hitl.md](phase-09-hitl.md) |
| 10 | [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) |
| 11 | [phase-11-agent-memory.md](phase-11-agent-memory.md) |
| 12 | [phase-12-evals.md](phase-12-evals.md) |

## External references

- [Restate AI patterns](https://docs.restate.dev/ai)
- [Restate Rust SDK](https://docs.restate.dev/develop/rust)
- [DataRobot LLM Gateway](https://docs.datarobot.com/en/docs/agentic-ai/genai-code/dr-llm-gateway.html)
- [Flux CD](https://fluxcd.io/flux/get-started/)
- [k3d](https://k3d.io/)
- [MCP Rust SDK (rmcp)](https://github.com/modelcontextprotocol/rust-sdk)
- [Agentic Harness Engineering (2026)](https://www.innobu.com/en/agentic-harness-engineering.html)
- [Anthropic — Building effective agents](https://www.anthropic.com/engineering/building-effective-agents)
- [OpenAI Agents SDK](https://openai.github.io/openai-agents-python/)
- [MCP specification](https://modelcontextprotocol.io/specification) · [Agent Skills](https://agentskills.io) · [AGENTS.md](https://agents.md)
- [OpenTelemetry GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/)
