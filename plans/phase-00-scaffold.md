# Phase 0 — Project Scaffold & Documentation

**Depends on:** nothing  
**Blocks:** all other phases  
**Estimated effort:** 1–2 days

## Goals

Establish the repository skeleton, local Restate infrastructure, and documentation conventions so every later phase has a stable foundation.

## Acceptance criteria

- [ ] `cargo build` succeeds on empty workspace (stub crates)
- [ ] `docker compose up` starts Restate server (ingress `:8080`, admin `:9070`)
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

---

## Files to create

### Root `Cargo.toml` (workspace)

```toml
[workspace]
resolver = "2"
members = [
  "crates/the-loop-types",
  "crates/the-loop-llm",
  "crates/the-loop-harness",
  "crates/the-loop-restate",
  "crates/the-loop-cli",
]

[workspace.package]
version = "0.1.0"
edition = "2021"
license = "Apache-2.0"

[workspace.dependencies]
tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tracing = "0.1"
thiserror = "2"
anyhow = "1"
```

**Why edition 2021:** Stable; Restate SDK does not require 2024 yet.

### Stub crates

Each crate gets minimal `lib.rs` / `main.rs` with `pub fn placeholder() {}` so `cargo build --workspace` passes.

| Crate | Type | Why separate |
|-------|------|--------------|
| `the-loop-types` | lib | Shared serde types avoid circular deps between harness and restate |
| `the-loop-llm` | lib | HTTP client testable in isolation |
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

```bash
DATAROBOT_API_KEY=your_token_here
DATAROBOT_API_URL=https://app.datarobot.com/api/v2
RESTATE_INGRESS_URL=http://localhost:8080
THE_LOOP_ARTIFACTS_DIR=./artifacts
RUST_LOG=info,the_loop=debug
```

Map to figment keys in Phase 8; for Phase 0 document only.

### `docs/DECISIONS.md`

ADR template for every non-obvious choice:

```markdown
## ADR-001: Rust over Python for harness runtime
**Status:** Accepted
**Context:** ...
**Decision:** ...
**Consequences:** ...
```

Seed ADR-001 (Rust), ADR-002 (Restate), ADR-003 (DR LLM Gateway only).

### `AGENTS.md`

Project-level instructions for agents working in this repo:
- Always use DR LLM Gateway
- Never commit secrets
- Follow `plans/` phase order
- Subagent tools must use allowlists

### `config/agents.yaml` (stub)

Empty `agents: {}` — populated in Phase 4.

### `rust-toolchain.toml`

```toml
[toolchain]
channel = "stable"
components = ["rustfmt", "clippy"]
```

**Why pin stable:** Reproducible CI; Restate SDK tested on stable.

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
│   └── skills/.gitkeep
├── crates/
│   ├── the-loop-types/
│   ├── the-loop-llm/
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

→ [phase-01-llm-gateway.md](phase-01-llm-gateway.md)
