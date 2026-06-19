# the-loop

Production-grade Rust agent harness for long-running, multi-agent tasks.

- **Harness runtime:** Rust (query loop, tools, permissions, context management)
- **Durable execution:** [Restate](https://restate.dev)
- **LLM:** [DataRobot LLM Gateway](https://docs.datarobot.com/en/docs/agentic-ai/genai-code/dr-llm-gateway.html) only
- **Patterns:** Claude Code / Cursor / OpenAI Agents SDK harness standards (2026)

## Documentation

All implementation plans live in [`plans/`](plans/):

| Phase | Document | Summary |
|-------|----------|---------|
| — | [00-master-plan.md](plans/00-master-plan.md) | Architecture overview and phase index |
| 0 | [phase-00-scaffold.md](plans/phase-00-scaffold.md) | Cargo workspace, Restate docker, docs |
| 1 | [phase-01-llm-gateway.md](plans/phase-01-llm-gateway.md) | DataRobot LLM Gateway Rust client |
| 2 | [phase-02-harness-core.md](plans/phase-02-harness-core.md) | QueryLoop, tools, context pipeline |
| 3 | [phase-03-restate-session.md](plans/phase-03-restate-session.md) | Session Virtual Object + durability |
| 4 | [phase-04-subagents.md](plans/phase-04-subagents.md) | spawn_subagent, workers, context firewalls |
| 5 | [phase-05-planner-judge.md](plans/phase-05-planner-judge.md) | Planner / Executor / Judge split |
| 6 | [phase-06-parallel-dag.md](plans/phase-06-parallel-dag.md) | DAG plans, parallel fan-out |
| 7 | [phase-07-mcp.md](plans/phase-07-mcp.md) | MCP tool integration (`rmcp`) |
| 8 | [phase-08-production.md](plans/phase-08-production.md) | OTel, Docker, CI, guardrails |
| 9 | [phase-09-hitl.md](plans/phase-09-hitl.md) | Human-in-the-loop, cancel, approvals |

## Status

Planning phase — see `plans/` before implementation begins.

## Repository

https://github.com/ahmdelemam/the-loop
