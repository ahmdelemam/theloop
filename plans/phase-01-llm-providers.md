# Phase 1 — Pluggable LLM Providers (`the-loop-llm`)

**Depends on:** [Phase 0](phase-00-scaffold.md)  
**Blocks:** Phase 2+  
**Estimated effort:** 3–4 days

> **Design context:** [architecture-extensibility.md](architecture-extensibility.md)

## Goals

Build a **provider-agnostic LLM layer** behind the `LlmProvider` trait. **DataRobot LLM Gateway** is the **default** adapter for org deployments; **OpenAI-compatible** and other backends are selectable via config without code changes.

## Acceptance criteria

- [ ] `LlmProvider` trait defined with `chat_completions` + optional `list_models`
- [ ] `DatarobotGatewayProvider` — default; uses DR catalog + chat/completions
- [ ] `OpenAiCompatibleProvider` — any OpenAI-shaped API (OpenAI, Azure, LiteLLM, Ollama)
- [ ] `build_provider(&LlmConfig)` factory from `config/llm.yaml`
- [ ] Per-agent model override in `agents.yaml` resolves provider + model
- [ ] Retries on 429/5xx at adapter level (still wrap in `ctx.run` in Restate)
- [ ] Tests: `MockLlmProvider`, wiremock for each adapter — no live API in CI

---

## Why trait-based providers (not DR-only)

| Requirement | How trait helps |
|-------------|-----------------|
| DataRobot as org default | `DatarobotGatewayProvider` selected in `llm.yaml` |
| Local dev without DR | Switch to `openai_compatible` + Ollama |
| Future Azure / Bedrock | New adapter crate module; harness unchanged |
| Unit tests | `MockLlmProvider` — no HTTP |
| Per-agent models | DR docs recommend different models per node — config only |

OpenAI Agents SDK separates “model” from “runtime”; we separate **provider adapter** from **harness**.

---

## Research: DataRobot LLM Gateway (default adapter)

Docs: [Use the DataRobot LLM gateway](https://docs.datarobot.com/en/docs/agentic-ai/genai-code/dr-llm-gateway.html)

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `{DATAROBOT_API_URL}/genai/llmgw/catalog/` | GET | Active models |
| `{DATAROBOT_API_URL}/genai/llmgw/chat/completions` | POST | Chat (OpenAI-compatible) |

**Why DR remains default:** Governance, unified billing, catalog of approved models for enterprise.

**Auth:** `Authorization: Bearer {DATAROBOT_API_KEY}` from env (never committed).

Model IDs: `datarobot/<provider>/<model>`.

---

## Research: OpenAI-compatible adapter

Same JSON request/response as OpenAI chat completions. Works with:

- OpenAI API (`https://api.openai.com/v1`)
- Azure OpenAI (deployment-specific base URL)
- [LiteLLM](https://github.com/BerriAI/litellm) proxy
- Ollama (`http://localhost:11434/v1`)

**Why one adapter for all:** Avoid N HTTP clients; 95% of providers copy OpenAI shape.

---

## Crate design

### Module layout

```
crates/the-loop-llm/
├── Cargo.toml
└── src/
    ├── lib.rs
    ├── provider.rs          # LlmProvider trait
    ├── types.rs             # ChatRequest, ChatResponse, Message, ToolCall
    ├── error.rs             # LlmError
    ├── factory.rs           # build_provider
    ├── config.rs            # LlmConfig serde
    └── adapters/
        ├── mod.rs
        ├── datarobot.rs     # DatarobotGatewayProvider
        ├── openai_compat.rs # OpenAiCompatibleProvider
        └── mock.rs          # MockLlmProvider (test)
```

### Dependencies

| Crate | Why |
|-------|-----|
| `reqwest` + `rustls` | Shared HTTP client for all adapters |
| `serde` / `serde_json` | Request/response types |
| `schemars` | Structured planner output schemas |
| `thiserror` | Typed errors per adapter |
| `async-trait` | `LlmProvider` async methods |
| `wiremock` | Dev-dep; mock HTTP per provider |

**Why no `openai` crate:** Adapters are thin; we control retries, tracing, and DR-specific catalog URL.

### `LlmProvider` trait

```rust
#[async_trait]
pub trait LlmProvider: Send + Sync + Debug {
    fn id(&self) -> &'static str;
    async fn chat_completions(&self, req: ChatRequest) -> Result<ChatResponse, LlmError>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        Ok(vec![])
    }
}
```

### `DatarobotGatewayProvider`

```rust
pub struct DatarobotGatewayProvider {
    http: Client,
    api_base: String,  // {DATAROBOT_API_URL}/genai/llmgw
    token: String,
}

impl DatarobotGatewayProvider {
    pub fn from_env() -> Result<Self, LlmError> { /* ... */ }
}

#[async_trait]
impl LlmProvider for DatarobotGatewayProvider {
    fn id(&self) -> &'static str { "datarobot" }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        // GET {api_base}/catalog/ — filter isActive
    }

    async fn chat_completions(&self, req: ChatRequest) -> Result<ChatResponse, LlmError> {
        // POST {api_base}/chat/completions
    }
}
```

### `OpenAiCompatibleProvider`

```rust
pub struct OpenAiCompatibleProvider {
    http: Client,
    base_url: String,  // must include /v1 or provider-specific path
    api_key: String,
    default_headers: HeaderMap,  // Azure api-version etc.
}
```

**Why configurable `base_url`:** Azure and proxies use different URL shapes — one field handles all.

### Factory

```rust
pub fn build_provider(cfg: &LlmConfig) -> Result<Arc<dyn LlmProvider>, LlmError> {
    match cfg.provider.as_str() {
        "datarobot" => Ok(Arc::new(DatarobotGatewayProvider::new(&cfg.datarobot)?)),
        "openai_compatible" => Ok(Arc::new(OpenAiCompatibleProvider::new(&cfg.openai_compatible)?)),
        p => Err(LlmError::UnknownProvider(p.into())),
    }
}
```

### `config/llm.yaml`

```yaml
provider: datarobot

datarobot:
  api_url_env: DATAROBOT_API_URL
  api_key_env: DATAROBOT_API_KEY

openai_compatible:
  base_url: https://api.openai.com/v1
  api_key_env: OPENAI_API_KEY
```

Loaded via figment in Phase 8; Phase 1 uses direct file load in tests.

---

## Restate integration (critical)

Handlers call through trait, always inside `ctx.run`:

```rust
let provider = app_state.llm.clone();  // Arc<dyn LlmProvider>
let response = ctx
    .run(move || {
        let p = provider.clone();
        let req = request.clone();
        async move { p.chat_completions(req).await }
    })
    .await?;
```

**Why:** Journal stores result; replay skips call — **any** provider benefits.

---

## Structured output helper

```rust
pub async fn chat_structured<T: DeserializeOwned>(
    provider: &dyn LlmProvider,
    mut req: ChatRequest,
) -> Result<T, LlmError> {
    req.response_format = Some(ResponseFormat::json_object());
    let resp = provider.chat_completions(req).await?;
    parse_json_content(&resp)
}
```

Works identically for DR and OpenAI backends that support `response_format`.

---

## Tests

| Test | Provider |
|------|----------|
| `datarobot_lists_active_models` | wiremock catalog |
| `datarobot_chat_bearer_auth` | wiremock completions |
| `openai_compat_ollama_shape` | wiremock with Ollama-like paths |
| `factory_selects_provider` | config parsing |
| `mock_provider_scripted_responses` | unit |

---

## CLI (`the-loop models`)

```bash
the-loop models                    # uses default provider from config
the-loop models --provider openai_compatible
```

**Why:** Discover models per backend without editing YAML.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Provider API drift | Adapter-specific integration tests |
| Ollama no tools | Document limitation; use DR/OpenAI for tool calls |
| Secret in config file | Only `*_env` keys in YAML |

## Next phase

→ [phase-02-harness-core.md](phase-02-harness-core.md)
