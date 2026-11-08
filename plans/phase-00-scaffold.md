# Phase 0 — Project Scaffold & Documentation

**Depends on:** nothing  
**Blocks:** all other phases  
**Estimated effort:** 1–2 days

## Goals

Establish the repository skeleton, local Restate infrastructure, and documentation conventions so every later phase has a stable foundation.

## Acceptance criteria

- [ ] `cargo build` succeeds on empty workspace (stub crates)
- [ ] `docker compose up` starts Restate server (ingress `:8080`, admin `:9070`) — **fast dev path**
- [ ] `deploy/` skeleton for GitOps (Kustomize base + `local` overlay) — see [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md)
- [ ] `config/llm.yaml`, `config/models.yaml`, `config/harness.yaml`, `config/sandbox.yaml`, `config/agents.yaml` stubs
- [ ] `AGENTS.md`, `docs/DECISIONS.md`, `.env.example` exist
- [ ] `restate deployments register` documented in README
- [ ] `.env` gitignored; secrets never committed

---

## Research summary

### Restate local deployment

Restate runs as a **single binary** (Rust implementation) acting as reverse proxy + durable execution engine. For development:

- **Ingress:** `http://localhost:8080` — CLI and external callers invoke handlers here
- **Admin UI:** `http://localhost:9070` — inspect invocations, journals, cancel stuck runs
- **Worker endpoint:** your Rust binary listens on `:9080`; Restate registers it via `restate deployments register http://localhost:9080`

Official image: `docker.restate.dev/restatedev/restate` (pin version to match `restate-sdk` compatibility — target **1.6+**).

References:
- [Restate quickstart](https://docs.restate.dev/quickstart)
- [Restate Rust SDK](https://docs.restate.dev/develop/rust)
- [sdk-rust compatibility matrix](https://github.com/restatedev/sdk-rust)

### Cargo workspace pattern

Rust workspaces split the harness into testable crates. This mirrors Claude Code's separation:
- `query.ts` → `the-loop-harness`
- `AgentTool/` → `the-loop-restate`
- `entrypoints/` → `the-loop-cli`

**Why workspace over monolith:** Phase 2 tests harness without Restate; Phase 1 tests LLM client with `wiremock` only.

### AGENTS.md convention

OpenAI Codex, Cursor, and Claude Code all use root-level agent instruction files. `AGENTS.md` is loaded into system context (progressive excerpt in Phase 2).

Reference: [OpenAI AGENTS.md](https://developers.openai.com/codex/guides/agents-md)

### GitOps + k3d (integration test path)

**Why not only docker compose:** Compose cannot validate Kubernetes manifests, sandbox RBAC, or Flux reconciliation. k3d gives a real API locally; Flux keeps cluster state in git — same PR deploys elsewhere later.

Tools to install (document in `deploy/README.md`):
- [k3d](https://k3d.io/) — K3s in Docker
- [flux](https://fluxcd.io/) — GitOps controller CLI
- [kubectl](https://kubernetes.io/docs/tasks/tools/)
- [sops](https://getsops.io/) + [age](https://age-encryption.org/) — encrypted secrets in git (Phase 10)

Phase 0 creates **empty** `deploy/` tree; Phase 10 fills manifests.

---

## Files to create

### Root `Cargo.toml` (workspace)

```toml
[workspace]
resolver = "2"
members = [
  "crates/the-loop-types",
  "crates/the-loop-llm",
  "crates/the-loop-sandbox",
  "crates/the-loop-memory",
  "crates/the-loop-harness",
  "crates/the-loop-restate",
  "crates/the-loop-cli",
]

[workspace.package]
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
license = "Apache-2.0"

[workspace.dependencies]
tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tracing = "0.1"
thiserror = "2"
anyhow = "1"
async-trait = "0.1"
chrono = { version = "0.4", features = ["serde"] }
uuid = { version = "1", features = ["v4", "serde"] }
indexmap = { version = "2", features = ["serde"] }
schemars = "1"
```

**Why edition 2024:** stable since Rust 1.85 (Feb 2025); edition is per crate, so it doesn't constrain dependencies like `restate-sdk`. Native async fn in traits (used by `AgentRuntime`) works on any edition ≥ 1.75.

**Why `indexmap` from day one:** anything serialized into prompts or Restate state must have deterministic ordering ([spec §6.1, §8](agent-loop-spec.md)).

### Stub crates

Each crate gets minimal `lib.rs` / `main.rs` with `pub fn placeholder() {}` so `cargo build --workspace` passes.

| Crate | Type | Why separate |
|-------|------|--------------|
| `the-loop-types` | lib | Canonical messages, events, state types — shared without circular deps |
| `the-loop-llm` | lib | `LlmProvider` trait + adapters (CommandCode default) + model registry |
| `the-loop-sandbox` | lib | `SandboxBackend` trait + Docker/local adapters |
| `the-loop-memory` | lib | `MemoryStore` trait + adapters (Phase 11; stub now so the layout is final) |
| `the-loop-harness` | lib | Core loop without Restate dependency |
| `the-loop-restate` | lib | Only crate that depends on `restate-sdk` |
| `the-loop-cli` | bin | Thin CLI; depends on all libs |

### `docker-compose.yml`

```yaml
services:
  restate:
    image: docker.restate.dev/restatedev/restate:1.6
    ports:
      - "8080:8080"   # ingress
      - "9070:9070"   # admin
    extra_hosts:
      - "host.docker.internal:host-gateway"
```

**Why `host.docker.internal`:** Worker runs on host in dev (`cargo run -- serve`); Restate container must reach `:9080`.

**Install Restate CLI** (for `deployments register`):
```bash
brew install restatedev/tap/restate
```

### `.env.example`

Already present at repo root (`.env.example`): `THE_LOOP_LLM_PROVIDER`, CommandCode / OpenAI-compatible keys, `THE_LOOP_SANDBOX_BACKEND`, `THE_LOOP_SANDBOX_IMAGE`, `RESTATE_INGRESS_URL`, `THE_LOOP_ARTIFACTS_DIR`, memory store + DB URL, `RUST_LOG`.

These `THE_LOOP_*` names are the canonical aliases; Phase 8 maps them into figment (`THE_LOOP__SECTION__KEY` for everything else). Phase 10 manifests use the same names.

### `docs/DECISIONS.md`

ADR template for every non-obvious choice:

```markdown
## ADR-001: Rust over Python for harness runtime
**Status:** Accepted
**Context:** ...
**Decision:** ...
**Consequences:** ...
```

Seed ADR-001 (Rust), ADR-002 (Restate + version matrix), ADR-003 (pluggable LLM — CommandCode gateway default), ADR-004 (pluggable sandbox — Docker default), ADR-005 (GitOps + k3d), ADR-007 (single agent loop over `AgentRuntime` — [agent-loop-spec.md](agent-loop-spec.md)). Full numbering: [architecture-extensibility.md § ADRs](architecture-extensibility.md).

### `AGENTS.md`

Project-level instructions for agents working in this repo (keep it short — it is loaded into every session's system prompt):
- Build/test commands: `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace -- -D warnings`
- LLM access only through the `LlmProvider` trait (CommandCode gateway is the default adapter — never call a vendor SDK directly)
- Loop behavior must conform to `plans/agent-loop-spec.md`; no second loop implementation
- No `Utc::now()` / `Uuid::new_v4()` / `HashMap` iteration in loop or handler code paths (determinism)
- Never commit secrets
- Follow `plans/` phase order
- Subagent tools must use allowlists

### `config/llm.yaml` (stub)

```yaml
provider: commandcode
commandcode:
  api_url_env: COMMANDCODE_API_URL
  api_key_env: COMMANDCODE_API_KEY
openai_compatible:
  base_url: https://api.openai.com/v1
  api_key_env: OPENAI_API_KEY
```

**Why file-based provider selection:** Change backend without recompile — see [architecture-extensibility.md](architecture-extensibility.md).

### `config/sandbox.yaml` (stub)

```yaml
backend: docker
docker:
  image: ghcr.io/ahmdelemam/the-loop-sandbox:latest
  network: isolated
local_fs:
  root: ./artifacts
```

### `config/models.yaml` (stub)

Model aliases, roles (`main`, `planner`, `judge`, `worker`, `summarizer`, `embedder`), capabilities, and prices — schema in [agent-loop-spec.md §12](agent-loop-spec.md). **Single source of truth** for model selection.

### `config/harness.yaml` (stub)

Loop limits (`max_turns`, `max_cost_usd`, `turns_per_invocation`, …) — schema in [agent-loop-spec.md §11](agent-loop-spec.md).

### `config/agents.yaml` (stub)

`agents: { main: { model: main, system_prompt_file: config/prompts/main.md } }` — subagents added in Phase 4. Agents reference model **aliases/roles**, never raw model ids.

### `deploy/` skeleton

```
deploy/
├── README.md
├── k3d/cluster.yaml
├── scripts/k3d-create.sh
├── base/.gitkeep
└── overlays/local/.gitkeep
```

**Why in Phase 0:** Establishes GitOps layout early; Phase 10 implements manifests.

### `rust-toolchain.toml`

```toml
[toolchain]
channel = "1.xx.0"   # pin the current stable release at implementation time; bump deliberately
components = ["rustfmt", "clippy"]
```

**Why pin an exact version (not `stable`):** `stable` moves every 6 weeks — new clippy lints break `-D warnings` CI unexpectedly. An exact pin gives reproducible builds; upgrades are a one-line PR.

---

## Directory tree after Phase 0

```
the-loop/
├── Cargo.toml
├── rust-toolchain.toml
├── docker-compose.yml
├── .env.example
├── .gitignore
├── AGENTS.md
├── README.md
├── config/
│   ├── agents.yaml
│   ├── harness.yaml
│   ├── llm.yaml
│   ├── models.yaml
│   ├── sandbox.yaml
│   ├── prompts/main.md
│   └── skills/.gitkeep      # Agent Skills format: skills/<name>/SKILL.md
├── deploy/                 # GitOps manifests (k3d local + future prod)
├── Makefile                # cluster-up, cluster-down (Phase 10)
├── crates/
│   ├── the-loop-types/
│   ├── the-loop-llm/
│   ├── the-loop-sandbox/
│   ├── the-loop-memory/
│   ├── the-loop-harness/
│   ├── the-loop-restate/
│   └── the-loop-cli/
├── docs/
│   └── DECISIONS.md
└── plans/
```

---

## Verification steps

```bash
docker compose up -d
curl -s http://localhost:9070/health   # Restate admin health
cargo build --workspace
cargo test --workspace                  # empty tests OK
```

---

## Risks

| Risk | Mitigation |
|------|------------|
| Restate/worker SDK version mismatch | Document pinned versions in README; ADR-002 |
| Docker port conflicts | Document ports; allow override via compose env |

## Next phase

→ [phase-01-llm-providers.md](phase-01-llm-providers.md)
