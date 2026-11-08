# Phase 1 — Pluggable LLM Providers (`the-loop-llm`)

**Depends on:** [Phase 0](phase-00-scaffold.md)  
**Blocks:** Phase 2+  
**Estimated effort:** 3–4 days

> **Design context:** [architecture-extensibility.md](architecture-extensibility.md)

## Goals

Build a **provider-agnostic LLM layer** behind the `LlmProvider` trait. **CommandCode gateway** is the **default** adapter for org deployments; **OpenAI-compatible** and other backends are selectable via config without code changes.

## Acceptance criteria

- [ ] `LlmProvider` trait over **canonical types** (`ModelRequest` / `ModelResponse` with content blocks, `StopReason`, `Usage`) — see [agent-loop-spec.md §2](agent-loop-spec.md)
- [ ] `CommandCodeProvider` — default; uses gateway `/models` catalog + chat/completions
- [ ] `OpenAiCompatibleProvider` — any OpenAI-shaped API (OpenAI, Azure, LiteLLM, Ollama)
- [ ] `build_provider(&LlmConfig)` factory from `config/llm.yaml`
- [ ] `config/models.yaml` registry (aliases, roles, context window, capabilities, prices) — agents reference aliases ([spec §12](agent-loop-spec.md))
- [ ] Usage incl. cached + reasoning tokens parsed; `finish_reason` mapped to `StopReason`
- [ ] Bounded adapter retries on 429/5xx/overload honoring `Retry-After`; per-request timeout (still wrapped in `ctx.run` in Restate)
- [ ] Optional `on_delta` streaming callback in the API (implementation can be v2)
- [ ] Tests: `MockLlmProvider`, wiremock for each adapter — no live API in CI

---

## Why trait-based providers (not CommandCode-only)

| Requirement | How trait helps |
|-------------|-----------------|
| CommandCode gateway as org default | `CommandCodeProvider` selected in `llm.yaml` |
| Local dev without gateway keys | Switch to `openai_compatible` + Ollama |
| Future Azure / Bedrock | New adapter crate module; harness unchanged |
| Unit tests | `MockLlmProvider` — no HTTP |
| Per-agent models | Gateway catalog lists many model families — config only |

OpenAI Agents SDK separates “model” from “runtime”; we separate **provider adapter** from **harness**.

---

## Research: CommandCode gateway (default adapter)

API: [CommandCode gateway](https://api.commandcode.ai/provider/v1) — OpenAI-compatible chat completions plus a model catalog.

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `{COMMANDCODE_API_URL}/models` | GET | Active models |
| `{COMMANDCODE_API_URL}/chat/completions` | POST | Chat (OpenAI-compatible) |

**Why CommandCode remains default:** Governance, unified billing, catalog of approved models for enterprise.

**Auth:** `Authorization: Bearer {COMMANDCODE_API_KEY}` from env (never committed).

Model IDs: as listed by `GET /models` (e.g. `gpt-5.5`, `deepseek/deepseek-v4-flash`). 85 of 96 gateway models speak `/chat/completions`; the rest are `/messages`-only (v2 adapter).

---

## Research: OpenAI-compatible adapter

Same JSON request/response as OpenAI chat completions. Works with:

- OpenAI API (`https://api.openai.com/v1`)
- Azure OpenAI (deployment-specific base URL)
- [LiteLLM](https://github.com/BerriAI/litellm) proxy
- Ollama (`http://localhost:11434/v1`)

**Why one adapter for all:** Avoid N HTTP clients; 95% of providers copy OpenAI shape.

### Known limits of Chat Completions (why canonical types matter)

| Feature | Chat Completions | Needed for |
|---------|------------------|------------|
| Reasoning carry-over between tool turns | Not supported (reasoning discarded) | Quality on reasoning models (GPT-5 class, Claude thinking) |
| Encrypted reasoning items | Responses API only (`include: ["reasoning.encrypted_content"]`, `store: false`) | Stateless + durable history in Restate |
| Thinking blocks with signatures | Anthropic Messages only | Claude extended thinking across tool calls |

v1 ships Chat Completions adapters (CommandCode gateway speaks this shape). Because the harness stores canonical `ContentBlock::Reasoning`, a **`OpenAiResponsesProvider`** (v1.1) and **`AnthropicMessagesProvider`** (v2) are additive adapters, not a history-format migration.

---

## Crate design

### Module layout

```
crates/the-loop-llm/
├── Cargo.toml
└── src/
    ├── lib.rs
    ├── provider.rs          # LlmProvider trait
    ├── request.rs           # ModelRequest (messages from the-loop-types, tools, tool_choice, response_format)
    ├── error.rs             # LlmError (classified: Transient | RateLimited{retry_after} | Auth | BadRequest | ContextOverflow)
    ├── factory.rs           # build_provider
    ├── config.rs            # LlmConfig serde
    ├── models.rs            # ModelRegistry from config/models.yaml (caps, prices, roles, fallbacks)
    ├── retry.rs             # bounded backoff honoring Retry-After
    ├── wire/
    │   └── chat_completions.rs  # canonical <-> OpenAI chat JSON (shared by CommandCode + OpenAI-compatible)
    └── adapters/
        ├── mod.rs
        ├── commandcode.rs   # CommandCodeProvider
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

**Why no `openai` crate:** Adapters are thin; we control retries, tracing, and the gateway-specific catalog URL.

### `LlmProvider` trait

```rust
#[async_trait]
pub trait LlmProvider: Send + Sync + Debug {
    fn id(&self) -> &str;
    async fn complete(&self, req: ModelRequest, on_delta: Option<&DeltaSink>) -> Result<ModelResponse, LlmError>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> { Ok(vec![]) }
    async fn embed(&self, _model: &str, _input: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        Err(LlmError::Unsupported("embeddings"))
    }
}

pub struct ModelRequest {
    pub model: String,                       // resolved provider model id (from alias)
    pub system: String,
    pub messages: Vec<Message>,              // canonical, the-loop-types
    pub tools: Vec<ToolSpecWire>,            // already sorted by the harness
    pub tool_choice: ToolChoice,             // Auto | None | Required | Named(String)
    pub parallel_tool_calls: Option<bool>,   // only if caps.supports.parallel_tool_calls
    pub max_output_tokens: u32,
    pub response_format: Option<ResponseFormat>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub cache_key: Option<String>,           // session_id -> prompt_cache_key where supported
}
```

**Why `complete` (not `chat_completions`):** the trait describes a canonical turn; "chat completions" is one wire format. `embed` lives here so Phase 11 can reuse provider auth/routing (CommandCode gateway exposes embeddings too).

**Error classification drives retries:** `RateLimited`/`Transient` → adapter retries (max 2) then Restate retries; `Auth`/`BadRequest` → terminal; `ContextOverflow` → the loop forces compaction and retries once.

### `CommandCodeProvider`

```rust
pub struct CommandCodeProvider {
    http: Client,
    api_base: String,  // {COMMANDCODE_API_URL}/genai/llmgw
    token: String,
}

impl CommandCodeProvider {
    pub fn from_env() -> Result<Self, LlmError> { /* ... */ }
}

#[async_trait]
impl LlmProvider for CommandCodeProvider {
    fn id(&self) -> &'static str { "commandcode" }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        // GET {api_base}/catalog/ — filter isActive
    }

    async fn complete(&self, req: ModelRequest, on_delta: Option<&DeltaSink>) -> Result<ModelResponse, LlmError> {
        // POST {api_base}/chat/completions via wire::chat_completions (shared with OpenAI-compatible)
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
        "commandcode" => Ok(Arc::new(CommandCodeProvider::new(&cfg.commandcode)?)),
        "openai_compatible" => Ok(Arc::new(OpenAiCompatibleProvider::new(&cfg.openai_compatible)?)),
        p => Err(LlmError::UnknownProvider(p.into())),
    }
}
```

### `config/llm.yaml`

```yaml
provider: commandcode

commandcode:
  api_url_env: COMMANDCODE_API_URL
  api_key_env: COMMANDCODE_API_KEY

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
        async move { p.complete(req, None).await.map(Json).map_err(to_handler_error) }
    })
    .name(format!("llm.turn.{turn}"))
    .retry_policy(RunRetryPolicy::default().initial_delay(Duration::from_secs(1)).max_attempts(5))
    .await?;
```

**Why:** Journal stores result; replay skips call — **any** provider benefits. Named steps make the Restate UI readable; the bounded retry policy turns persistent failure into a terminal error the loop can handle (wrap-up / Failed) instead of retrying forever. Inside Phase 3 this lives in `RestateRuntime::llm`, not in handler code.

---

## Structured output helper

```rust
pub async fn complete_structured<T: DeserializeOwned + JsonSchema>(
    provider: &dyn LlmProvider,
    caps: &ModelCaps,
    mut req: ModelRequest,
) -> Result<T, LlmError> {
    req.response_format = Some(if caps.supports.json_schema {
        ResponseFormat::json_schema::<T>(/* strict */ true)
    } else {
        ResponseFormat::json_object()   // + schema pasted into the prompt
    });
    let resp = provider.complete(req, None).await?;
    parse_and_validate::<T>(&resp)      // one repair attempt with the validation error, then Err
}
```

**Why strict JSON schema when available:** structured outputs with `strict: true` remove most malformed-plan failures; the `json_object` fallback keeps older/local models usable.

---

## Tests

| Test | Provider |
|------|----------|
| `commandcode_lists_models` | wiremock catalog |
| `commandcode_chat_bearer_auth` | wiremock completions |
| `openai_compat_ollama_shape` | wiremock with Ollama-like paths |
| `factory_selects_provider` | config parsing |
| `mock_provider_scripted_responses` | unit |
| `finish_reason_maps_to_stop_reason` | `length` → `MaxTokens`, `tool_calls` → `ToolUse` |
| `usage_parses_cached_tokens` | `prompt_tokens_details.cached_tokens` → `Usage.cached_input_tokens` |
| `retry_after_honored` | 429 with header → waits, then succeeds |
| `tool_args_string_roundtrip` | Chat Completions JSON-string args ↔ canonical `Value` |
| `model_registry_validates_aliases` | Unknown alias in agents.yaml fails at startup |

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
| Ollama / small models weak at tools | `supports.tools` in models.yaml; startup error if an agent needing tools uses such a model |
| Reasoning lost on Chat Completions | Canonical `Reasoning` blocks; Responses adapter in v1.1 |
| Secret in config file | Only `*_env` keys in YAML |

## Next phase

→ [phase-02-harness-core.md](phase-02-harness-core.md)
