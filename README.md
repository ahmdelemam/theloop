# the-loop

Production-grade Rust agent harness for long-running, multi-agent tasks.

- **Harness runtime:** Rust (query loop, tools, permissions, context management)
- **Durable execution:** [Restate](https://restate.dev)
- **LLM:** Pluggable [`LlmProvider`](plans/architecture-extensibility.md) — [CommandCode gateway](https://api.commandcode.ai/provider/v1) **default**; OpenAI-compatible and others via config
- **Sandbox:** Pluggable [`SandboxBackend`](plans/architecture-extensibility.md) — **Docker default**; extensible to K8s Job / other runtimes
- **Deploy:** [GitOps (Flux) + k3d](plans/phase-10-gitops-k3d.md) for local cluster parity with production
- **Patterns:** Claude Code / Cursor / OpenAI Agents SDK harness standards (2026)

## Documentation

All implementation plans live in [`plans/`](plans/):

| Doc | Summary |
|-----|---------|
| [00-master-plan.md](plans/00-master-plan.md) | Architecture overview |
| [agent-loop-spec.md](plans/agent-loop-spec.md) | **Normative agent loop contract** |
| [architecture-extensibility.md](plans/architecture-extensibility.md) | **LLM + sandbox pluggability** |
| [phase-00-scaffold.md](plans/phase-00-scaffold.md) | Workspace, compose, deploy skeleton |
| [phase-01-llm-providers.md](plans/phase-01-llm-providers.md) | `LlmProvider` trait + adapters |
| [phase-02-harness-core.md](plans/phase-02-harness-core.md) | QueryLoop + `SandboxBackend` |
| [phase-03 … phase-09](plans/README.md) | Restate, subagents, MCP, production, HITL |
| [phase-10-gitops-k3d.md](plans/phase-10-gitops-k3d.md) | Flux + k3d GitOps deployment |
| [phase-11-agent-memory.md](plans/phase-11-agent-memory.md) | **Tiered memory + `MemoryStore`** |
| [phase-12-evals.md](plans/phase-12-evals.md) | Record/replay + eval suites |

## Dev workflows

| Workflow | Command | When |
|----------|---------|------|
| Fast iteration | `docker compose up` + `cargo run -- serve` | Harness / LLM development |
| GitOps integration | `make cluster-up` (k3d + Flux) | Validate K8s manifests, sandbox in cluster |

## Quick start

```bash
docker compose up -d --wait   # Restate: ingress :8080, admin :9070
cargo build --workspace
```

## Status

Phase 0 scaffold landed — crates, config stubs, and local Restate via compose.
Implementation follows `plans/` phase by phase, one PR per phase.

## Repository

https://github.com/ahmdelemam/the-loop
