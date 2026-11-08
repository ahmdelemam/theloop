//! OpenAI-compatible adapter: any provider speaking the OpenAI chat shape
//! (OpenAI, Azure OpenAI, LiteLLM proxy, local vLLM, Ollama's `/v1`).

use async_trait::async_trait;
use secrecy::SecretString;

use crate::config::OpenAiCompatConfig;
use crate::error::{LlmError, LlmErrorKind};
use crate::models::ModelInfo;
use crate::provider::{DeltaSink, env_secret, secret_str};
use crate::request::ModelRequest;
use the_loop_types::ModelResponse;

#[derive(Debug, Clone)]
pub struct OpenAiCompatibleProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: SecretString,
    default_headers: reqwest::header::HeaderMap,
}

impl OpenAiCompatibleProvider {
    pub fn from_config(cfg: &OpenAiCompatConfig) -> Result<Self, LlmError> {
        // Missing/empty key is fine for local servers (Ollama); it surfaces
        // as an auth error from the server if one is actually required.
        let api_key = match &cfg.api_key_env {
            Some(var) => env_secret(var)
                .ok()
                .unwrap_or_else(|| SecretString::from(String::new())),
            None => SecretString::from(String::new()),
        };
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key,
            default_headers: reqwest::header::HeaderMap::new(),
        })
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
    }

    pub fn with_header(mut self, name: &'static str, value: &str) -> Self {
        self.default_headers
            .insert(name, value.parse().expect("valid header value"));
        self
    }

    /// Test/embedding constructor: explicit parts, no env.
    pub fn new_test(http: reqwest::Client, base_url: String, api_key: &str) -> Self {
        Self {
            http,
            base_url,
            api_key: SecretString::from(api_key.to_string()),
            default_headers: reqwest::header::HeaderMap::new(),
        }
    }
}

#[async_trait]
impl crate::provider::LlmProvider for OpenAiCompatibleProvider {
    fn id(&self) -> &str {
        "openai_compatible"
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        let url = format!("{}/models", self.base_url);
        let res = self
            .http
            .get(&url)
            .bearer_auth(secret_str(&self.api_key))
            .headers(self.default_headers.clone())
            .send()
            .await
            .map_err(|e| LlmError::transient(format!("GET /models failed: {e}")))?;
        let body: serde_json::Value = res.json().await.map_err(|e| {
            LlmError::new(LlmErrorKind::Transient, format!("bad /models JSON: {e}"))
        })?;
        let data = body
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| arr.to_vec())
            .unwrap_or_default();
        Ok(data
            .iter()
            .map(|m| ModelInfo {
                id: m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                name: m.get("name").and_then(|v| v.as_str()).map(String::from),
                context_length: None,
                capabilities: Vec::new(),
            })
            .collect())
    }

    async fn complete(
        &self,
        req: ModelRequest,
        _on_delta: Option<&DeltaSink>,
    ) -> Result<ModelResponse, LlmError> {
        let headers = if self.default_headers.is_empty() {
            None
        } else {
            Some(&self.default_headers)
        };
        super::commandcode::complete_openai_compatible(
            &self.http,
            &self.base_url,
            secret_str(&self.api_key),
            headers,
            req,
            "openai_compatible",
        )
        .await
    }
}
