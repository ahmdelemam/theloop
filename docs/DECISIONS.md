# Architecture Decision Records

Template:

```
## ADR-NNN: <title>
**Status:** Accepted | Proposed | Superseded by ADR-MMM
**Context:** ...
**Decision:** ...
**Consequences:** ...
```

## ADR-001: Rust over Python for the harness runtime
**Status:** Accepted
**Context:** The harness owns permissions, sandbox dispatch, context budgets,
hooks, and durability — systems code with concurrency and low-latency demands.
**Decision:** Implement the harness runtime in Rust as a Cargo workspace of
focused crates (types / llm / sandbox / memory / harness / restate / cli).
**Consequences:** Compile-time state machines, single static binary, no GC
pauses; slower iteration than Python, mitigated by crate-level test isolation.

## ADR-002: Restate for durable execution, with a pinned version matrix
**Status:** Accepted
**Context:** LLM/tool/subagent steps must survive crashes and be replayable
without re-executing side effects.
**Decision:** Restate as the outer durability layer: Session Virtual Object,
Awakeables for HITL, `ctx.run` around every provider call. Pin the server
image and the Rust SDK version in a compatibility table (below).
**Consequences:** Journal growth must be managed per turn (spec §8); the Rust
SDK churn risk is mitigated by keeping `the-loop-restate` the only crate that
depends on it.

### Version matrix (verified against server 1.6, as of 2026-11-08)

| restate-sdk (Rust) | Server 1.6 |
|--------------------|:----------:|
| 0.7                | ✅ |
| 0.8                | ✅ |
| 0.9                | ✅ |
| 0.10               | ✅ |
| 0.11               | ✅ |
| **0.12 (pinned)**  | ✅ (used; `min_protocol_version 5`, `max_protocol_version 7`) |

Pinned: `restate-sdk = "=0.12.0"` (workspace dependency), the newest
sdk-rust release in the upstream compatibility matrix for server 1.6.
Features requiring Restate ≥ 1.7 (typed ingress clients, `/restate/`
routes, scope/limit keys) are deliberately unused. Server image pinned in
`docker-compose.yml` (`docker.restate.dev/restatedev/restate:1.6`, running
1.6.2). Registration
goes through the admin API (`:9070`), invocation ingress through `:8080`;
the worker registers with `http://host.docker.internal:9080` so the
container can reach the host worker.

## ADR-003: Pluggable LLM via `LlmProvider`; CommandCode gateway as default
**Status:** Accepted
**Context:** Providers change (governance, cost, local dev); the harness must
not be rewritten when they do.
**Decision:** A `LlmProvider` trait over canonical types. Default adapter is
the CommandCode gateway (OpenAI-compatible: `/chat/completions` + `/models`);
any OpenAI-shaped endpoint is selectable via `config/llm.yaml` with no code
change.
**Consequences:** Canonical message model required up front; per-provider
quirks isolated in adapters; embeddings not available via the gateway
(route through `openai_compatible` or a dedicated embedder in Phase 11).

## ADR-004: Pluggable sandbox via `SandboxBackend`; Docker default
**Status:** Accepted
**Context:** Tools must run isolated from the harness host; isolation backends
vary by environment (Docker locally, K8s Jobs in prod).
**Decision:** `SandboxBackend` trait; `DockerSandboxBackend` default,
`LocalFsBackend` for tests. Egress off by default (spec §13).
**Consequences:** Tools target the trait, not Docker; prod parity through the
k3d local cluster.

## ADR-005: GitOps + k3d for deploy parity
**Status:** Accepted
**Context:** Compose validates services but not Kubernetes manifests, sandbox
RBAC, or Flux reconciliation.
**Decision:** Flux reconciles `deploy/` into a k3d cluster locally; production
uses the same overlays. Compose remains the fast dev path.
**Consequences:** Two integration surfaces maintained (compose + k3d); the
same manifests exercise both, so drift is caught locally. The sandbox
Role is reserved for a Kubernetes Job backend. The worker binary still
implements `docker` and `local_fs` only, so production does not mount a
Docker socket and does not pretend that backend exists.

## ADR-007: One agent loop over `AgentRuntime`
**Status:** Accepted
**Context:** Multiple loop implementations diverge (CLI vs Restate vs evals).
**Decision:** A single `QueryLoop::drive` over an `AgentRuntime` trait
(`InMemoryRuntime` for tests, `RestateRuntime` for prod) — normative contract
in `plans/agent-loop-spec.md`.
**Consequences:** Every runtime change lands in one place; spec conformance
tests (spec §14) run against both runtimes.

## ADR-008: MCP stdio servers share the worker UID
**Status:** Accepted
**Context:** Phase 7 connects local MCP servers over stdio. A subprocess
started by the worker can read the worker's files and, if it inherited the
environment, provider credentials.
**Decision:** Stdio MCP servers run as the same user as the worker. The
subprocess environment is an explicit allowlist (`env_clear`, then the
server's `env` map with `${VAR}` expansion). Server commands pin a version.
Remote OAuth is deferred. Workspace-touching servers should later move
inside the session sandbox; this phase does not.
**Consequences:** A compromised or malicious stdio server can act as the
worker user. Operators keep the server list short and do not pass secret
env vars the tool does not need.

## ADR-009: Approvals suspend on Restate awakeables
**Status:** Accepted
**Context:** Destructive actions need a person in the loop, and the wait
must survive a worker restart without polling.
**Decision:** `Ask` decisions create an awakeable, write `pending_approval`
from the exclusive handler, and wait until `Session/approve` resolves it
or `approval_timeout_secs` (default 24h) elapses. The shared approve
handler does not write state. Cancel uses the admin API against the
in-flight invocation. "Always allow" records the tool name for the rest
of that invocation.
**Consequences:** One pending approval per session. The audit trail is
the journal plus the approval log line (who, action, when).

## ADR-017: A task carries a cumulative budget
**Status:** Accepted
**Context:** Every session ran under the global `config/harness.yaml` limits.
A caller (a person, the workload API, an eval) could not say "this task may
spend $0.50 and 20 turns", so cheap tasks shared the expensive default and
nothing stopped a runaway task short of the global ceiling.
**Decision:** `UserMessage.budget` carries an optional `TaskBudget` with four
dimensions — turns, tokens, dollars, wall-clock seconds. Each `Some` dimension
is a CEILING: `Limits::cap_with` takes the `min`, so a budget can only shorten
a run and never raises a limit. All four are cumulative over the session,
matching what `Limits::check` already compares. The budget is resolved on the
first submit and persisted in `LoopStateHeader.budget`, so every later segment
and follow-up honours the same ceiling. Child grants are sliced from the capped
limits (`budget_slice`), so a subagent cannot spend past the task budget.
Exhaustion is `Incomplete` with the trigger in the wrap-up summary, never
`Failed`.
**Consequences:** `the-loop run --budget "tokens=150k,cost=1.5"` and the
workload API's `budget` field set it; `status` reports it. Planner and Judge
calls still run on their own service budgets, so a budget bounds the session
loop and its workers, not the planner/judge LLM calls. `0` is rejected because
it can never be honoured.
