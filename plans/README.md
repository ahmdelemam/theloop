# Implementation Plans — the-loop

This folder contains the **detailed, phase-by-phase implementation plans** for the-loop production agent harness.

## How to read these docs

1. Start with **[00-master-plan.md](00-master-plan.md)** for architecture, harness-standard mapping, and crate layout.
2. Implement phases **in order** — each phase builds on the previous.
3. Each phase doc includes:
   - **Goals** and acceptance criteria
   - **Research references** (Restate, DR docs, industry harness patterns)
   - **Files to create** with rationale
   - **API / type sketches**
   - **Tests** to write
   - **Risks** and mitigations

## Phase dependency graph

```mermaid
flowchart LR
  P0[Phase 0 Scaffold] --> P1[Phase 1 LLM]
  P1 --> P2[Phase 2 Harness]
  P2 --> P3[Phase 3 Restate]
  P3 --> P4[Phase 4 Subagents]
  P4 --> P5[Phase 5 Planner Judge]
  P4 --> P6[Phase 6 Parallel]
  P5 --> P6
  P2 --> P7[Phase 7 MCP]
  P3 --> P8[Phase 8 Production]
  P3 --> P9[Phase 9 HITL]
  P8 --> P9
```

## Harness standard coverage

| # | Harness component | Primary phase |
|---|-------------------|---------------|
| 1 | System prompt + skills | 0, 2 |
| 2 | Tool registry | 2, 7 |
| 3 | Sandbox | 2, 4 |
| 4 | Permission model | 2, 4, 9 |
| 5 | Memory & state | 3, 6 |
| 6 | Context management | 2, 6 |
| 7 | Subagent orchestration | 4, 6 |
| 8 | Hooks | 2, 8 |
| 9 | Observability | 8 |
| 10 | Eval loop (Judge) | 5 |

## External references

- [Restate AI patterns](https://docs.restate.dev/ai)
- [Restate Rust SDK](https://docs.restate.dev/develop/rust)
- [DataRobot LLM Gateway](https://docs.datarobot.com/en/docs/agentic-ai/genai-code/dr-llm-gateway.html)
- [MCP Rust SDK (rmcp)](https://github.com/modelcontextprotocol/rust-sdk)
- [Agentic Harness Engineering (2026)](https://www.innobu.com/en/agentic-harness-engineering.html)
