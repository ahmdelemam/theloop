//! CommandCode gateway adapter (default): OpenAI-compatible chat completions
//! plus a `/models` catalog.

use async_trait::async_trait;
use secrecy::SecretString;
use tracing::debug;

use crate::error::{LlmError, LlmErrorKind};
use crate::models::ModelInfo;
use crate::provider::{DeltaSink, env_secret, secret_str};
use crate::request::ModelRequest;
use crate::retry::{parse_retry_after, with_retries};
use crate::wire::chat_completions;
use the_loop_types::ModelResponse;

/// Gateway client. Model ids are as listed by `GET /models`
/// (e.g. `gpt-5.5`, `deepseek/deepseek-v4-flash`).
#[derive(Debug, Clone)]
pub struct CommandCodeProvider {
    http: reqwest::Client,
    api_base: String,
    token: SecretString,
}

impl CommandCodeProvider {
    /// Build from `config/llm.yaml`'s `commandcode:` section (env indirection).
    pub fn from_config(cfg: &crate::config::CommandCodeConfig) -> Result<Self, LlmError> {
        let api_base = cfg.api_url();
        let token = env_secret(cfg.api_key_env.as_deref().unwrap_or("COMMANDCODE_API_KEY"))?;
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?,
            api_base,
            token,
        })
    }

    /// Build straight from env (`COMMANDCODE_API_URL` optional,
    /// `COMMANDCODE_API_KEY` required).
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_config(&crate::config::CommandCodeConfig {
            api_url_env: Some("COMMANDCODE_API_URL".into()),
            api_key_env: Some("COMMANDCODE_API_KEY".into()),
        })
    }

    /// Test/embedding constructor: explicit parts, no env.
    pub fn new_test(http: reqwest::Client, api_base: String, token: &str) -> Self {
        Self {
            http,
            api_base,
            token: SecretString::from(token.to_string()),
        }
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
    }

    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into();
        self
    }
}

#[async_trait]
impl crate::provider::LlmProvider for CommandCodeProvider {
    fn id(&self) -> &str {
        "commandcode"
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        let url = format!("{}/models", self.api_base.trim_end_matches('/'));
        let res = self
            .http
            .get(&url)
            .bearer_auth(secret_str(&self.token))
            .send()
            .await
            .map_err(|e| LlmError::transient(format!("GET /models failed: {e}")))?;
        let status = res.status();
        let body: serde_json::Value = res.json().await.map_err(|e| {
            LlmError::new(LlmErrorKind::Transient, format!("bad /models JSON: {e}"))
        })?;
        if !status.is_success() {
            let kind = classify_status(status.as_u16());
            return Err(LlmError::new(
                kind,
                format!("GET /models returned {status}: {body}"),
            ));
        }
        let data = body
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| LlmError::transient("/models has no `data` array"))?;
        Ok(data
            .iter()
            .map(|m| ModelInfo {
                id: m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                name: m.get("name").and_then(|v| v.as_str()).map(String::from),
                context_length: m.get("context_length").and_then(|v| v.as_u64()),
                capabilities: m
                    .get("supported_endpoints")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect())
    }

    async fn complete(
        &self,
        req: ModelRequest,
        _on_delta: Option<&DeltaSink>,
    ) -> Result<ModelResponse, LlmError> {
        complete_openai_compatible(
            &self.http,
            &self.api_base,
            secret_str(&self.token),
            None,
            req,
            "commandcode",
        )
        .await
    }
}

/// Shared wire path: POST `{base}/chat/completions` with the canonical request
/// mapped to OpenAI chat JSON, then parse back to canonical. Used by the
/// CommandCode adapter and the OpenAI-compatible adapter (one client, one
/// parser — phase-01 plan).
pub(crate) async fn complete_openai_compatible(
    http: &reqwest::Client,
    api_base: &str,
    bearer: &str,
    extra_headers: Option<&reqwest::header::HeaderMap>,
    req: ModelRequest,
    provider_id: &str,
) -> Result<ModelResponse, LlmError> {
    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));
    let body = chat_completions::build_body(&req, provider_id);
    debug!(url = %url, model = %req.model, "llm complete");

    with_retries(|| async {
        let mut builder = http
            .post(&url)
            .bearer_auth(bearer)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&body);
        if let Some(h) = extra_headers {
            builder = builder.headers(h.clone());
        }
        let res = builder
            .send()
            .await
            .map_err(|e| LlmError::transient(format!("POST chat/completions failed: {e}")))?;
        let status = res.status();
        let retry_after = parse_retry_after(
            res.headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        let raw: serde_json::Value = res.json().await.map_err(|e| {
            LlmError::new(
                LlmErrorKind::Transient,
                format!("bad completions JSON: {e}"),
            )
        })?;
        if !status.is_success() {
            let kind = classify_status(status.as_u16());
            let mut err = LlmError::new(
                kind,
                format!(
                    "chat/completions returned {status}: {}",
                    error_summary(&raw)
                ),
            );
            err.retry_after = retry_after;
            return Err(err);
        }
        chat_completions::parse_response(&raw, provider_id)
    })
    .await
}

/// Map HTTP status to error classification driving retry policy.
fn classify_status(status: u16) -> LlmErrorKind {
    match status {
        401 | 403 => LlmErrorKind::Auth,
        400 | 404 | 422 => LlmErrorKind::BadRequest,
        429 => LlmErrorKind::RateLimited,
        s if (500..=599).contains(&s) => LlmErrorKind::Transient,
        _ => LlmErrorKind::Other,
    }
}

fn error_summary(raw: &serde_json::Value) -> String {
    raw.get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| raw.to_string())
}
