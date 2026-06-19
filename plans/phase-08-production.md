# Phase 8 — Production Hardening

**Depends on:** [Phase 3](phase-03-restate-session.md)  
**Blocks:** Phase 9 (partial overlap)  
**Estimated effort:** 4–5 days

## Goals

Make the-loop **deployable, observable, and safe** for production use: tracing, container images, CI, config management, guardrails, graceful shutdown.

## Acceptance criteria

- [ ] OpenTelemetry traces exported (OTLP or stdout in dev)
- [ ] Multi-stage `Dockerfile` produces minimal runtime image (+ `deploy/sandbox-image/Dockerfile`)
- [ ] GitHub Actions: `fmt`, `clippy`, `test` on PR
- [ ] `figment`-based layered config (includes `llm.yaml`, `sandbox.yaml`)
- [ ] Global guardrails: max turns, max parallel workers, max session duration
- [ ] Graceful shutdown on SIGTERM (drain MCP, destroy sandboxes, stop HTTP server)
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

### DataRobot external agent monitoring

Optional: OTel export compatible with [DR external agent monitoring](https://docs.datarobot.com) — instrument spans with `session_id`, `agent_type`, `model`, token usage from DR response `usage` field.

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
session.run { session_id, goal }
├── planner.plan
├── wave.execute { wave_index }
│   ├── worker.execute { step_id, agent_type }
│   └── worker.execute { ... }
├── llm.synthesize
├── judge.evaluate
└── turn { n }
    ├── context.prepare
    ├── llm.chat { model, input_tokens, output_tokens }
    └── tool { name }
```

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
    pub datarobot: DataRobotConfig,
    pub restate: RestateConfig,
    pub harness: HarnessConfig,
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Deserialize)]
pub struct HarnessConfig {
    pub max_turns: u32,              // default 50
    pub max_parallel_workers: usize, // default 4
    pub max_session_duration_secs: u64, // default 86400 (24h)
    pub artifacts_dir: PathBuf,
    pub default_planner_model: String,
    pub default_worker_model: String,
}
```

Load order: `config/default.toml` → `config/local.toml` (optional) → env vars (`THE_LOOP__HARNESS__MAX_TURNS`).

**Why figment:** 12-factor; no secrets in toml files.

---

## Guardrails

```rust
pub struct Guardrails {
    pub max_turns: u32,
    pub max_parallel_workers: usize,
    pub max_spawn_depth: u32,
    pub max_judge_iterations: u32,
    pub session_timeout: Duration,
}

impl Guardrails {
    pub fn check_turn(&self, turn: u32) -> Result<(), GuardrailExceeded>;
    pub fn check_session_age(&self, started: DateTime<Utc>) -> Result<(), GuardrailExceeded>;
}
```

On exceed: set `TaskStatus::Failed` with clear message; `TerminalError` to stop Restate retries.

### `TerminalError` mapping

| Condition | Error |
|-----------|-------|
| LLM returns invalid JSON after 3 tries | Terminal |
| Permission denied | Terminal |
| Guardrail exceeded | Terminal |
| DR 401 auth | Terminal |
| DR 429 after client retries | Transient (Restate retries) |

Reference: [Restate error handling](https://docs.restate.dev/ai/patterns/error-handling)

---

## Dockerfile (multi-stage)

```dockerfile
# Stage 1: build
FROM rust:1.85-bookworm AS builder
WORKDIR /app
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
      - DATAROBOT_API_KEY
      - DATAROBOT_API_URL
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

**No live DR API in CI** — all tests use wiremock/mocks.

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

**Why:** MCP child processes must be reaped; in-flight Restate handlers complete via journal on restart.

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
```

---

## Tests

| Test | Description |
|------|-------------|
| `config_loads_from_env` | figment override |
| `guardrail_max_turns` | Loop stops at limit |
| `terminal_error_no_retry` | Mock Restate behavior |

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
