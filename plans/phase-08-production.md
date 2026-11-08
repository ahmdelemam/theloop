# Phase 8 — Production Hardening

**Depends on:** [Phase 3](phase-03-restate-session.md)  
**Blocks:** Phase 9 (partial overlap)  
**Estimated effort:** 4–5 days

## Goals

Make the-loop **deployable, observable, and safe** for production use: tracing, container images, CI, config management, guardrails, graceful shutdown.

## Acceptance criteria

- [ ] OpenTelemetry traces exported (OTLP or stdout in dev) using **GenAI semantic conventions** (`gen_ai.*`)
- [ ] Metrics: tokens (input/cached/output), cost USD, tool calls/errors, cache hit ratio, compactions, approvals pending
- [ ] Multi-stage `Dockerfile` produces minimal runtime image (+ `deploy/sandbox-image/Dockerfile`)
- [ ] GitHub Actions: `fmt`, `clippy`, `test`, `cargo deny` on PR; replay eval suite (Phase 12)
- [ ] `figment`-based layered config over the YAML files in `config/` + `THE_LOOP__*` env overrides
- [ ] Global limits per [spec §11](agent-loop-spec.md): turns, tokens, cost, duration, parallel workers, spawn depth
- [ ] Sandbox reaper: destroys containers/volumes of finished or idle sessions (label-based)
- [ ] Graceful shutdown on SIGTERM (stop accepting, drain MCP, stop HTTP server) — **do not** destroy session sandboxes; Restate resumes those sessions on the next worker, cleanup is the reaper's job
- [ ] Health endpoint for k8s/load balancers
- [ ] Images published to GHCR for Flux — see [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md)

---

## Research summary

### Observability in agent harnesses

From [harness engineering](https://www.innobu.com/en/agentic-harness-engineering.html) and OpenAI Codex practices:

- **Logs** — structured, per turn/tool/subagent
- **Traces** — span hierarchy: `session.run` → `turn.N` → `tool.name` / `llm.call`
- **Restate admin UI** — invocation journal for durability debugging

OpenAI agents query their own traces (LogQL) to verify PRs — aspirational for v2.

Restate integrations: [Langfuse](https://docs.restate.dev/ai/ecosystem-integrations/langfuse), [Arize Phoenix](https://docs.restate.dev/ai/ecosystem-integrations/arize-phoenix)

### External agent monitoring

Optional: OTel export to a vendor of choice (Langfuse / Arize Phoenix have Restate integrations) — instrument spans with `session_id`, `agent_type`, `model`, token usage from the gateway response `usage` field.

---

## OpenTelemetry setup

### Dependencies

```toml
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "json"] }
tracing-opentelemetry = "0.31"
opentelemetry = "0.30"
opentelemetry-otlp = { version = "0.30", features = ["grpc-tonic"] }
```

### Span hierarchy

```
invoke_agent main { gen_ai.agent.name, gen_ai.conversation.id=session_id }
├── turn { n }
│   ├── context.prepare { tokens_before, tokens_after, cleared, compacted }
│   ├── chat {model} { gen_ai.operation.name=chat, gen_ai.provider.name, gen_ai.request.model,
│   │                  gen_ai.response.model, gen_ai.usage.input_tokens, gen_ai.usage.output_tokens,
│   │                  gen_ai.response.finish_reasons, the_loop.cached_input_tokens, the_loop.cost_usd }
│   └── execute_tool {name} { gen_ai.tool.name, gen_ai.tool.call.id, the_loop.is_error, the_loop.permission }
├── invoke_agent explore { subagent_id }      # child spans via Worker
├── planner.plan / wave.execute / judge.evaluate   # orchestrated mode only
```

**Why GenAI semantic conventions:** Langfuse, Arize Phoenix, Datadog, and Grafana understand `gen_ai.*` attributes natively — dashboards and cost views work without custom mapping. Prompt/response content is **off by default** (opt-in `capture_content: true`) because it may contain secrets or PII.

Spans are emitted from the runtime (`emit` + step wrappers), so replayed steps are not double-counted: emit LLM spans only when the step actually executed (not when served from the journal).

### Initialization (`the-loop-cli`)

```rust
fn init_tracing(config: &TelemetryConfig) -> Result<()> {
    if config.otlp_endpoint.is_some() {
        // OTLP exporter for production
    } else {
        tracing_subscriber::fmt().with_env_filter(EnvFilter::from_default_env()).init();
    }
    Ok(())
}
```

**Why `tracing` over `log`:** Restate SDK uses `tracing`; async span enter/exit.

---

## Configuration (`figment`)

```rust
#[derive(Debug, Deserialize)]
pub struct AppConfig {
    pub llm: LlmConfig,            // config/llm.yaml      — provider endpoints (secrets by *_env reference)
    pub models: ModelRegistry,     // config/models.yaml   — aliases, roles, caps, prices
    pub agents: AgentConfig,       // config/agents.yaml
    pub sandbox: SandboxConfig,    // config/sandbox.yaml
    pub memory: MemoryConfig,      // config/memory.yaml
    pub mcp: McpConfig,            // config/mcp.yaml
    pub harness: HarnessConfig,    // config/harness.yaml  — limits (spec §11), artifacts_dir
    pub restate: RestateConfig,
    pub telemetry: TelemetryConfig,
}
```

Load order: `config/*.yaml` (dir from `THE_LOOP_CONFIG_DIR`, default `./config`) → `config/local/*.yaml` (optional, gitignored) → env vars `THE_LOOP__<SECTION>__<KEY>` (e.g. `THE_LOOP__HARNESS__LIMITS__MAX_TURNS=80`).

Convenience env aliases kept from `.env.example`: `THE_LOOP_LLM_PROVIDER` → `llm.provider`, `THE_LOOP_SANDBOX_BACKEND` → `sandbox.backend`, `THE_LOOP_MEMORY_STORE` → `memory.store`.

**Why one format (YAML) and no provider-specific field in `AppConfig`:** earlier drafts mixed TOML defaults with YAML provider files and a hard-coded gateway config, contradicting the pluggable `LlmProvider`. Startup validates cross-references (agent → model alias → provider; agent tool allowlists → registered tools) and fails fast.

**Why figment:** 12-factor layering; secrets only via env (`*_env` indirection), never in files.

---

## Guardrails

Budget limits (turns, tokens, cost, duration) are enforced **inside the loop** by `Limits` ([spec §4, §11](agent-loop-spec.md)) with graceful wrap-up → `TaskStatus::Incomplete`. This phase adds the **platform** guardrails:

```rust
pub struct PlatformGuardrails {
    pub max_parallel_workers: usize,     // per session
    pub max_spawn_depth: u32,
    pub max_judge_iterations: u32,
    pub max_concurrent_sessions: usize,  // per worker deployment — reject submit with clear error
    pub max_sandboxes: usize,            // host protection
}
```

**Input/output guardrails (OpenAI Agents SDK pattern), optional hooks:**
- `user_prompt_submit` hook: reject/flag prompts matching policy (cheap classifier model via `fast` alias).
- `stop` hook: scan final answer for secrets (regex for key formats) before it is stored/returned.

On platform-limit violation: `TerminalError` with a clear message (no Restate retries).

### `TerminalError` mapping

| Condition | Error |
|-----------|-------|
| LLM returns invalid JSON after 3 tries | Terminal |
| Permission denied | Terminal |
| Guardrail exceeded | Terminal |
| CommandCode 401 auth | Terminal |
| CommandCode 429 after client retries | Transient (Restate retries) |

Reference: [Restate error handling](https://docs.restate.dev/ai/patterns/error-handling)

---

## Dockerfile (multi-stage)

```dockerfile
# Stage 1: build (cargo-chef caches dependency layers — rebuilds drop from minutes to seconds)
FROM rust:1-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release -p the-loop-cli

# Stage 2: runtime
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/the-loop /usr/local/bin/
COPY config /etc/the-loop/config
ENV THE_LOOP_CONFIG_DIR=/etc/the-loop/config
EXPOSE 9080
ENTRYPOINT ["the-loop", "serve"]
```

**Why debian-slim:** `uvx`/`npx` for MCP may need separate sidecar in k8s — document pattern.

### docker-compose (full stack)

```yaml
services:
  restate:
    image: docker.restate.dev/restatedev/restate:1.6
    ports: ["8080:8080", "9070:9070"]

  worker:
    build: .
    environment:
      - COMMANDCODE_API_KEY
      - COMMANDCODE_API_URL
      - RESTATE_INGRESS_URL=http://restate:8080
    depends_on: [restate]
    ports: ["9080:9080"]
```

---

## GitHub Actions CI

```yaml
# .github/workflows/ci.yml
name: CI
on: [push, pull_request]
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with: { components: rustfmt, clippy }
      - run: cargo fmt --all -- --check
      - run: cargo clippy --workspace -- -D warnings
      - run: cargo test --workspace
```

**No live gateway API in CI** — all tests use wiremock/mocks.

---

## Graceful shutdown

```rust
tokio::select! {
    _ = HttpServer::serve(...) => {},
    _ = signal::ctrl_c() => {
        tracing::info!("Shutting down");
        mcp_manager.shutdown().await;
        // HttpServer graceful shutdown if supported
    }
}
```

**Why:** MCP child processes must be reaped; in-flight Restate handlers complete via journal on restart (on the same or another worker), so their sandboxes must survive the shutdown.

---

## Health check

```rust
// Optional axum sidecar on :9090 or Restate metadata
GET /health -> 200 { "status": "ok", "mcp_servers": 3 }
```

For k8s `livenessProbe` / `readinessProbe`.

---

## Artifact TTL cleanup

```rust
// Cron or startup sweep: delete artifacts/ older than 7 days
pub fn cleanup_artifacts(dir: &Path, max_age: Duration) -> Result<usize>;

// Sandbox reaper (every 5 min): list containers/volumes labelled the-loop.session=<id>,
// ask Session/<id>/status; destroy if Done|Failed|Cancelled|Incomplete and idle > sandbox_idle_ttl,
// or if the session is unknown (orphan from a crashed create).
pub async fn reap_sandboxes(backend: &dyn SandboxBackend, ingress: &Url, idle_ttl: Duration) -> Result<usize>;
```

**Why a reaper:** cancellation, crashes between create and checkpoint, and abandoned follow-up sessions all leak containers; deterministic names + labels make orphan detection exact.

---

## Tests

| Test | Description |
|------|-------------|
| `config_loads_from_env` | figment override |
| `config_cross_refs_validated` | Unknown model alias / tool name fails startup |
| `guardrail_max_concurrent_sessions` | Excess submit rejected |
| `terminal_error_no_retry` | Mock Restate behavior |
| `spans_genai_attributes` | `chat` span carries `gen_ai.usage.*` and model attributes |
| `reaper_removes_orphans` | Labelled container without session is destroyed |

---

## Deployment paths

| Environment | Restate | Worker | Sandbox | Why |
|-------------|---------|--------|---------|-----|
| **Fast dev** | docker compose | `cargo run` | Docker on host | No k8s overhead |
| **Local GitOps** | k3d manifest | Flux deployment | Docker via socket or in-cluster | Manifest validation |
| **Production** | k3d/EKS/GKE | Flux + GHCR image | K8s Job backend (v2) | GitOps single path |

Full GitOps design: [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md).

Reference: [Restate Cloud](https://restate.dev/cloud), [Connecting services](https://docs.restate.dev/cloud/connecting-services)

---

## Risks

| Risk | Mitigation |
|------|------------|
| OTel overhead | Sample 10% in prod |
| Docker image size | slim base; optional MCP sidecar |
| Secret injection | k8s secrets → env; never bake in image |

## Next phase

→ [phase-09-hitl.md](phase-09-hitl.md)
