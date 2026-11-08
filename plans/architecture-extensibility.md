# Architecture — Pluggable LLM Providers & Sandboxes

> Cross-cutting design: swap infrastructure without rewriting the harness.

## Why extensibility matters

A production harness must not hard-code vendors. Teams use different LLM backends (CommandCode gateway, direct OpenAI, Azure, Ollama for dev) and different isolation runtimes (Docker today, Kubernetes+gVisor, E2B, Modal tomorrow).

**Principle:** The harness (`QueryLoop`, tools, permissions) depends on **traits**, not concrete HTTP clients or container runtimes. Configuration selects implementations at startup — same pattern OpenAI Agents SDK uses for “bring your own model” and Codex uses for sandbox backends.

This follows the **ports and adapters** (hexagonal) architecture:
- **Ports** = `LlmProvider`, `SandboxBackend`, `MemoryStore` traits
- **Adapters** = `CommandCodeProvider`, `DockerSandboxBackend`, `PostgresMemoryStore`, …

---

## LLM provider abstraction

### Why a trait, not a single gateway client

| Reason | Explanation |
|--------|-------------|
| **Org default vs local dev** | Production uses the CommandCode gateway for governance; developers may use Ollama or OpenAI directly offline. |
| **OpenAI-compatible ecosystem** | CommandCode gateway, LiteLLM, Azure OpenAI, vLLM all speak the same chat/completions shape — one adapter covers many backends. |
| **Testability** | `MockLlmProvider` in unit tests without wiremock. |
| **Per-agent routing** | Planner on Claude-via-CommandCode, worker on GPT-via-direct — config-driven, not code forks. |

### Port: `LlmProvider`

```rust
// crates/the-loop-llm/src/provider.rs

#[async_trait]
pub trait LlmProvider: Send + Sync + std::fmt::Debug {
    /// Stable id for logs and metrics, e.g. "commandcode", "openai_compatible"
    fn id(&self) -> &str;

    /// One canonical model turn (provider-neutral messages, tools, stop reason, usage).
    async fn complete(&self, req: ModelRequest, on_delta: Option<&DeltaSink>) -> Result<ModelResponse, LlmError>;

    /// Optional: not all providers expose a catalog (Ollama uses fixed model list)
    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        Ok(vec![])
    }

    /// Optional: used by Phase 11 memory recall
    async fn embed(&self, model: &str, input: &[String]) -> Result<Vec<Vec<f32>>, LlmError>;
}
```

**Why canonical request/response types (not raw Chat Completions JSON):** reasoning items and thinking blocks must round-trip between tool turns, and Chat Completions cannot carry them. See [agent-loop-spec.md §2](agent-loop-spec.md).

**Why `list_models` default empty:** Direct OpenAI and the CommandCode gateway both expose `/models`; Ollama uses config-only model names.

### Adapters (implementations)

| Adapter | When to use | Why we build it |
|---------|-------------|-----------------|
| **`CommandCodeProvider`** | Default gateway for org deployments | Governance, unified billing, catalog of approved models |
| **`OpenAiCompatibleProvider`** | OpenAI, Azure OpenAI, LiteLLM proxy, local vLLM | Single HTTP client; `base_url` + `api_key` config |
| **`OllamaProvider`** | Local dev without cloud keys | Thin wrapper over `OpenAiCompatibleProvider` with Ollama defaults |

Future (v2, no code change to harness): `AnthropicNativeProvider` if native Messages API features needed.

### Factory

```rust
// crates/the-loop-llm/src/factory.rs

pub fn build_provider(config: &LlmConfig) -> Result<Arc<dyn LlmProvider>, LlmError> {
    match config.provider_type.as_str() {
        "commandcode" => Ok(Arc::new(CommandCodeProvider::new(&config.commandcode)?)),
        "openai_compatible" => Ok(Arc::new(OpenAiCompatibleProvider::new(&config.openai_compatible)?)),
        other => Err(LlmError::UnknownProvider(other.into())),
    }
}
```

**Why factory + `Arc<dyn>`:** Restate handlers and `QueryLoop` share one provider instance; config file picks implementation.

### Configuration (`config/llm.yaml`)

```yaml
# Default provider for all agents unless overridden in agents.yaml
provider: commandcode  # commandcode | openai_compatible

commandcode:
  api_url_env: COMMANDCODE_API_URL      # why env: secrets not in git
  api_key_env: COMMANDCODE_API_KEY
  # Resolved URLs:
  #   catalog: {api_url}/models
  #   chat:    {api_url}/chat/completions

openai_compatible:
  base_url: https://api.openai.com/v1
  api_key_env: OPENAI_API_KEY
  # Works for Azure: base_url: https://{resource}.openai.azure.com/openai/deployments/{dep}
```

Per-agent override in `config/agents.yaml`:

```yaml
agents:
  planner:
    model: planner     # role or alias from config/models.yaml
  explore:
    model: fast
```

Model ids, providers, context windows, capabilities, and prices live **only** in `config/models.yaml` ([spec §12](agent-loop-spec.md)). **Why:** one place to upgrade a model; the context pipeline and cost accounting need the same metadata.

### Restate rule (unchanged)

All `LlmProvider` calls inside handlers **must** go through `RestateRuntime::llm`, which wraps `provider.complete(...)` in a named `ctx.run` with a bounded retry policy, so replay skips completed LLM steps regardless of backend ([spec §7](agent-loop-spec.md)).

---

## Sandbox backend abstraction

### Why not only `ExecutionSandbox` on local filesystem

Claude Code uses git worktrees; OpenAI Agents SDK uses **container sandboxes**; Cursor uses isolated workspaces. Filesystem-only sandbox:
- Cannot isolate `shell` from host
- Cannot enforce CPU/memory/network limits
- Does not match production agent security model

**Default for the-loop:** **Docker container per session** (or per subagent). Code uses `SandboxBackend` trait so we can add K8s Job sandboxes later without changing `shell` or `write_file` tools.

### Port: `SandboxBackend`

```rust
// crates/the-loop-sandbox/src/backend.rs

#[async_trait]
pub trait SandboxBackend: Send + Sync {
    fn id(&self) -> &str;

    async fn create(&self, opts: SandboxCreateOptions) -> Result<SandboxHandle, SandboxError>;

    async fn exec(&self, handle: &SandboxHandle, cmd: ExecSpec) -> Result<ExecResult, SandboxError>;

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError>;

    async fn write_file(&self, handle: &SandboxHandle, path: &str, content: &[u8]) -> Result<(), SandboxError>;

    async fn destroy(&self, handle: &SandboxHandle) -> Result<(), SandboxError>;
}

pub struct SandboxCreateOptions {
    pub session_id: String,
    pub subagent_id: Option<String>,
    pub image: String,           // from config, e.g. the-loop-sandbox:latest
    pub workspace_mount: PathBuf,
    pub env: HashMap<String, String>,
    pub network: SandboxNetwork, // Isolated | Bridge (config)
}
```

**Why these methods map 1:1 to tools:** `shell` → `exec`; `read_file`/`write_file` → backend methods. Tools never touch Docker API directly.

### Adapters

| Adapter | Default? | Why |
|---------|----------|-----|
| **`DockerSandboxBackend`** | **Yes (v1)** | Runs on dev machine and inside k3d nodes; industry-standard isolation; `bollard` crate for Docker API |
| **`LocalFsSandboxBackend`** | Dev fallback | Fast unit tests; `THE_LOOP_SANDBOX_BACKEND=local_fs` when Docker unavailable |
| **`KubernetesJobSandboxBackend`** | v2 | Sandbox pod in k3d/prod cluster; same GitOps manifests |

Future: E2B, Modal, Firecracker — implement `SandboxBackend` only.

### Why Docker as default (not K8s Job in v1)

1. **Simpler local loop:** `docker compose` + `cargo run` works before k3d is up.
2. **Same trait on k3d:** Worker pod mounts Docker socket OR we switch config to `kubernetes` backend when running in cluster.
3. **OpenAI Agents SDK alignment:** Container sandbox is the reference production pattern.

### Configuration (`config/sandbox.yaml`)

```yaml
backend: docker   # docker | local_fs | kubernetes

docker:
  image: ghcr.io/ahmdelemam/the-loop-sandbox:latest
  network: isolated          # no egress by default — why: agent shell safety
  allowed_commands:          # prefix allowlist for exec — UX filter only; the container is the security boundary
    - cargo
    - git
    - rg
    - grep
  memory_limit_mb: 2048
  cpu_quota: 100000

local_fs:
  root: ./artifacts          # only for tests / CI without Docker

kubernetes:
  namespace: the-loop-sandboxes
  service_account: sandbox-runner
  # Used when worker runs in k3d with RBAC to create Jobs
```

### Crate layout addition

```
crates/
├── the-loop-sandbox/     # NEW: trait + docker + local_fs backends
│   ├── src/
│   │   ├── lib.rs
│   │   ├── backend.rs
│   │   ├── docker.rs     # bollard
│   │   ├── local_fs.rs
│   │   └── factory.rs
```

**Why separate crate:** `the-loop-harness` stays free of Docker/k8s deps; only links sandbox when needed.

### Sandbox image (`docker/sandbox/Dockerfile`)

Minimal image with `git`, `ripgrep`, `ca-certificates` — agent shell runs **inside** this image, not on host.

**Why dedicated image:** Reproducible tool environment; versioned in GitOps like worker image.

---

## Memory store abstraction

### Why a trait, not “just pgvector” or only Mem0

| Reason | Explanation |
|--------|-------------|
| **Restate ≠ long-term memory** | Session K/V is working memory for one task; cross-session recall needs a dedicated store |
| **Tiered model** | Working (context), episodic (events), semantic (facts), procedural (skills) — different write/read paths |
| **Vendor choice** | Postgres+pgvector self-hosted (GitOps default) vs Mem0/Zep managed APIs |
| **Testability** | `FileMemoryStore` for CI without database |

Full design: [phase-11-agent-memory.md](phase-11-agent-memory.md).

### Port: `MemoryStore`

```rust
#[async_trait]
pub trait MemoryStore: Send + Sync {
    fn id(&self) -> &'static str;
    async fn remember(&self, scope: &MemoryScope, record: MemoryRecord) -> Result<String, MemoryError>;
    async fn recall(&self, scope: &MemoryScope, query: &str, opts: RecallOptions) -> Result<Vec<MemoryRecord>, MemoryError>;
    async fn append_episode(&self, scope: &MemoryScope, episode: EpisodeRecord) -> Result<(), MemoryError>;
    async fn upsert_semantic_fact(&self, scope: &MemoryScope, fact: SemanticFact) -> Result<MemoryWriteAction, MemoryError>;
}
```

### Adapters

| Adapter | Default? | Why |
|---------|----------|-----|
| `PostgresMemoryStore` | Prod + k3d | ACID, pgvector, deploy via Flux |
| `SqliteMemoryStore` | Dev | No cluster required |
| `FileMemoryStore` | Bootstrap | Claude-style markdown; Phase 11a |
| `Mem0Adapter` | Optional | Drop-in SaaS extraction |
| `ZepAdapter` | Optional | Temporal fact validity |

**Consolidation** runs in Restate (`ctx.run`) at session end — extracts facts from transcript via `LlmProvider`, writes to store. **Recall** is JIT via agent tools (`remember`, `recall`), not auto-stuffed every turn.

---

## How components wire together

```mermaid
flowchart TB
  subgraph config [Config YAML]
    LlmYaml[llm.yaml]
    SandboxYaml[sandbox.yaml]
    MemoryYaml[memory.yaml]
  end

  subgraph factories [Factories at startup]
    LlmFactory[build_provider]
    SandboxFactory[build_sandbox_backend]
    MemoryFactory[build_memory_store]
  end

  subgraph harness [the-loop-harness]
    QueryLoop[QueryLoop]
    Tools[shell / read / write tools]
  end

  LlmYaml --> LlmFactory
  SandboxYaml --> SandboxFactory
  MemoryYaml --> MemoryFactory
  LlmFactory --> QueryLoop
  SandboxFactory --> Tools
  MemoryFactory --> Tools
  MemoryFactory --> QueryLoop
  QueryLoop -->|dyn LlmProvider| CC[CommandCode gateway]
  QueryLoop -->|dyn LlmProvider| OAI[OpenAI compatible]
  Tools -->|dyn SandboxBackend| Docker[Docker]
  Tools -->|dyn SandboxBackend| LocalFs[Local FS]
```

---

## Testing strategy per backend

| Layer | LLM | Sandbox | Memory |
|-------|-----|---------|--------|
| Unit tests | `MockLlmProvider` | `LocalFsSandboxBackend` | `FileMemoryStore` |
| Integration | `wiremock` | `DockerSandboxBackend` | testcontainers Postgres |
| k3d cluster | CommandCode or mock gateway | Docker or K8s Job | Postgres in cluster |

---

## ADRs to add (`docs/DECISIONS.md`)

Canonical ADR list (all phase docs use these numbers):

- **ADR-001:** Rust for harness runtime
- **ADR-002:** Restate for durable execution (+ SDK/server version matrix)
- **ADR-003:** LLM via `LlmProvider` trait; CommandCode gateway as default adapter, not sole implementation
- **ADR-004:** Sandbox via `SandboxBackend` trait; Docker default; local FS for tests only
- **ADR-005:** GitOps (Flux) + k3d — [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md)
- **ADR-006:** Memory via `MemoryStore` trait; Postgres+pgvector default; Mem0/Zep optional — [phase-11-agent-memory.md](phase-11-agent-memory.md)
- **ADR-007:** Single agent loop over `AgentRuntime`; canonical message model — [agent-loop-spec.md](agent-loop-spec.md)
- **ADR-008:** MCP servers as subprocesses — trust and isolation model ([phase-07-mcp.md](phase-07-mcp.md))
- **ADR-009:** Human oversight & audit trail (EU AI Act) — [phase-09-hitl.md](phase-09-hitl.md)

---

## Related plans

- [phase-01-llm-providers.md](phase-01-llm-providers.md) — implementation detail for LLM adapters
- [phase-02-harness-core.md](phase-02-harness-core.md) — tools use `SandboxBackend`
- [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) — deploy worker + Restate + sandbox image via GitOps
- [phase-11-agent-memory.md](phase-11-agent-memory.md) — tiered memory + `MemoryStore` adapters
