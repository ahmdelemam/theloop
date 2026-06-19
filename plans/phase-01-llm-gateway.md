# Phase 1 — DataRobot LLM Gateway Client (`the-loop-llm`)

**Depends on:** [Phase 0](phase-00-scaffold.md)  
**Blocks:** Phase 2+  
**Estimated effort:** 2–3 days

## Goals

Build a production HTTP client for all LLM operations. Every agent (orchestrator, planner, workers, judge) uses this crate — single integration point for governance and billing.

## Acceptance criteria

- [ ] `LlmGateway::from_env()` loads `DATAROBOT_API_KEY` + `DATAROBOT_API_URL`
- [ ] `list_models()` returns active catalog entries
- [ ] `chat_completions()` sends OpenAI-compatible requests
- [ ] `chat_structured<T>()` parses JSON schema / tool responses
- [ ] Retries on 429/5xx with exponential backoff (outside Restate handlers; inside use `ctx.run`)
- [ ] Unit tests with `wiremock` — no live API in CI

---

## Research summary

### DataRobot LLM Gateway API

Official docs: [Use the DataRobot LLM gateway](https://docs.datarobot.com/en/docs/agentic-ai/genai-code/dr-llm-gateway.html)

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `{DATAROBOT_API_URL}/genai/llmgw/catalog/` | GET | List models (`data[].model`, `isActive`) |
| `{DATAROBOT_API_URL}/genai/llmgw/chat/completions` | POST | Chat completions (OpenAI-compatible) |

**Base URL assembly:**
- API endpoint: `https://app.datarobot.com/api/v2` (or EU/JP variants)
- Gateway base: `{endpoint}/genai/llmgw` (chat appends `/chat/completions`)

**Auth:** `Authorization: Bearer {DATAROBOT_API_KEY}`

**Model ID format:** `datarobot/<provider>/<model>` e.g. `datarobot/azure/gpt-5-mini-2025-08-07`, `datarobot/anthropic/claude-sonnet-4-5-...`

Per-agent model routing (planner = large, workers = fast) is a [documented DR pattern](https://docs.datarobot.com/latest/en/docs/agentic-ai/agentic-develop/agentic-llm-providers-metadata.html): each node can specify a different catalog model.

### OpenAI-compatible request shape

```json
{
  "model": "datarobot/anthropic/claude-sonnet-4-5-20250929",
  "messages": [{"role": "system", "content": "..."}, {"role": "user", "content": "..."}],
  "tools": [...],
  "tool_choice": "auto",
  "temperature": 0.0,
  "response_format": { "type": "json_object" }
}
```

Supports standard OpenAI parameters: `temperature`, `max_completion_tokens`, `tools`, `tool_choice`.

### Restate integration rule (critical)

Inside Restate handlers, **never call the gateway directly**. Always:

```rust
let response = ctx
    .run(|| gateway.chat_completions(request.clone()))
    .await?;
```

**Why:** Restate journals `ctx.run` results. On replay after crash, completed LLM calls are **not re-executed** — saves cost and prevents duplicate side effects.

The `the-loop-llm` crate provides the raw async function; `the-loop-restate` wraps it in `ctx.run`.

Reference: [Restate durable agents](https://docs.restate.dev/ai/patterns/durable-agents), [ContextSideEffects](https://docs.rs/restate-sdk/latest/restate_sdk/context/trait.ContextSideEffects.html)

---

## Crate design

### Dependencies

| Crate | Version | Why |
|-------|---------|-----|
| `reqwest` | 0.12 | Async HTTP, connection pool, HTTP/2 |
| `reqwest` feature `rustls-tls` | — | Pure Rust TLS; no system OpenSSL |
| `serde` / `serde_json` | 1 | Request/response types |
| `schemars` | 0.8 | JSON Schema for structured planner output |
| `thiserror` | 2 | `GatewayError` enum |
| `tracing` | 0.1 | Log request IDs, latency (not message bodies in prod) |
| `wiremock` | 0.6 | Dev-dep for tests |

**Why not `openai` Rust crate:** Thin wrapper adds little; we need DR-specific catalog endpoint and error mapping. Full control over retries and telemetry.

### Module layout

```
crates/the-loop-llm/
├── Cargo.toml
└── src/
    ├── lib.rs
    ├── client.rs       # LlmGateway struct
    ├── catalog.rs      # ModelInfo, list_models
    ├── chat.rs         # ChatRequest, ChatResponse, Message, ToolCall
    ├── error.rs        # GatewayError
    └── structured.rs   # chat_structured<T: Deserialize>
```

### Core types (`chat.rs`)

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,  // System | User | Assistant | Tool
    pub content: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatResponse {
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
}
```

### `LlmGateway` API

```rust
pub struct LlmGateway {
    http: reqwest::Client,
    base_url: String,  // DATAROBOT_API_URL without trailing slash
    token: String,
}

impl LlmGateway {
    pub fn from_env() -> Result<Self, GatewayError>;
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, GatewayError>;
    pub async fn chat_completions(&self, req: ChatRequest) -> Result<ChatResponse, GatewayError>;
    pub async fn chat_structured<T: DeserializeOwned>(
        &self,
        req: ChatRequest,
    ) -> Result<T, GatewayError>;
}
```

### Error handling

```rust
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("rate limited")]
    RateLimited,
    #[error("model not in catalog: {0}")]
    UnknownModel(String),
    #[error("invalid JSON response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("missing env: {0}")]
    Config(String),
}
```

**Retry policy (client-level, for non-Restate tests):**
- Retry: 429, 502, 503, 504
- Backoff: 1s, 2s, 4s, max 3 attempts
- Do **not** retry 400, 401, 404 → map to `TerminalError` at Restate boundary

### Catalog parsing

Response shape (from DR Agent Assist scripts):
```json
{ "data": [{ "model": "...", "isActive": true, "provider": "...", "contextSize": 200000 }] }
```

Filter `isActive == true`. Normalize model names to include `datarobot/` prefix if missing.

### Model selection helper

```rust
pub fn pick_default_model(models: &[ModelInfo]) -> Option<String> {
    // Prefer claude-sonnet / gpt-5 / gemini-2.5 pro families
    // Fallback: first active model
}
```

Used by CLI `the-loop models` and config validation.

---

## Tests (`wiremock`)

| Test | Asserts |
|------|---------|
| `list_models_parses_catalog` | Mock GET catalog → vec of ModelInfo |
| `chat_completions_sends_bearer` | Authorization header present |
| `chat_structured_parses_json` | `response_format: json_object` round-trip |
| `rate_limit_retries` | 429 twice then 200 → success |

```rust
#[tokio::test]
async fn chat_completions_sends_bearer() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/genai/llmgw/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(sample_response()))
        .mount(&mock)
        .await;
    // ...
}
```

---

## Security notes

- Never log full `messages` at `info` level (PII/secrets)
- Redact `DATAROBOT_API_KEY` in error messages
- Use `reqwest` timeout: 120s default for long completions

---

## Risks

| Risk | Mitigation |
|------|------------|
| Catalog API shape changes | Defensive parsing; log raw body on parse failure at `debug` |
| Model-specific params (e.g. thinking) | `extra_body: serde_json::Value` escape hatch |

## Next phase

→ [phase-02-harness-core.md](phase-02-harness-core.md)
