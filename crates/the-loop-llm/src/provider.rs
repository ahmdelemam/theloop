//! The `LlmProvider` trait: one canonical turn for every backend.

use std::fmt::Debug;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};

use crate::error::LlmError;
use crate::request::ModelRequest;
use the_loop_types::ModelResponse;

/// Text-delta sink for streaming (v1 keeps the hook; adapters may implement
/// streaming in v2 — see phase-01 plan).
pub type DeltaSink = dyn Fn(&str) + Send + Sync;

/// A completed turn: response message + stop reason, or an error.
pub type TurnResult = Result<ModelResponse, LlmError>;

/// Provider-agnostic LLM interface. Implementations translate canonical
/// [`ModelRequest`]s to their wire format and translate responses back to
/// canonical [`ModelResponse`]s with a mapped [`StopReason`].
#[async_trait]
pub trait LlmProvider: Send + Sync + Debug {
    /// Stable id for logs and metrics, e.g. `"commandcode"`, `"openai_compatible"`.
    fn id(&self) -> &str;

    /// One canonical model turn.
    async fn complete(&self, req: ModelRequest, on_delta: Option<&DeltaSink>) -> TurnResult;

    /// Models this provider can serve. Defaults to empty — direct OpenAI has
    /// `/models`, the CommandCode gateway exposes the same shape, Ollama uses
    /// config-only names.
    async fn list_models(&self) -> Result<Vec<crate::models::ModelInfo>, LlmError> {
        Ok(vec![])
    }

    /// Embeddings. The CommandCode gateway exposes no `/embeddings` today
    /// (verified: 0/96 catalog entries), so this defaults to
    /// `Unsupported`; Phase 11 routes through a provider that supports it.
    async fn embed(&self, _model: &str, _input: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        Err(LlmError::unsupported("embeddings"))
    }
}

/// Read a secret from an env var named in config. Never logged (spec §13).
pub(crate) fn env_secret(var_name: &str) -> Result<SecretString, LlmError> {
    let val = std::env::var(var_name).map_err(|_| {
        LlmError::config(format!(
            "environment variable `{var_name}` is not set (secrets are env-only; \
             copy .env.example to .env and fill it in)"
        ))
    })?;
    let trimmed = val.trim().to_string();
    if trimmed.is_empty() {
        return Err(LlmError::config(format!(
            "environment variable `{var_name}` is empty"
        )));
    }
    Ok(SecretString::from(trimmed))
}

/// Convenience for adapters: expose the secret for one header build.
pub(crate) fn secret_str(s: &SecretString) -> &str {
    s.expose_secret()
}
