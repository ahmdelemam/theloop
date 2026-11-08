//! Typed LLM errors. Classification drives retry policy:
//! `RateLimited`/`Transient` → bounded adapter retries, then caller (Restate)
//! retries; `Auth`/`BadRequest`/`Unsupported` → terminal; `ContextOverflow` →
//! the loop forces compaction and retries once (spec/phase-01).

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorKind {
    /// Network failure / 5xx / provider overload — safe to retry.
    Transient,
    /// 429 or provider rate-limit signal, with optional Retry-After hint.
    RateLimited,
    /// Bad or missing credentials — retrying cannot help.
    Auth,
    /// Malformed request (schema, unknown model, ...).
    BadRequest,
    /// Context window exceeded — caller must compact, then retry once.
    ContextOverflow,
    /// Feature not supported by this provider (e.g. embeddings).
    Unsupported,
    /// Config problem (missing env, unknown provider name, bad YAML).
    Config,
    /// The model refused the request.
    Refusal,
    /// Anything not covered above.
    Other,
}

#[derive(Debug, Error)]
#[error("{kind:?}: {message}")]
pub struct LlmError {
    pub kind: LlmErrorKind,
    pub message: String,
    /// Retry-After seconds when `kind == RateLimited`.
    pub retry_after: Option<u64>,
}

impl LlmError {
    pub fn new(kind: LlmErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn transient(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::Transient, msg)
    }

    pub fn rate_limited(msg: impl Into<String>, retry_after: Option<u64>) -> Self {
        Self {
            kind: LlmErrorKind::RateLimited,
            message: msg.into(),
            retry_after,
        }
    }

    pub fn auth(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::Auth, msg)
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::BadRequest, msg)
    }

    pub fn context_overflow(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::ContextOverflow, msg)
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::Unsupported, msg)
    }

    pub fn config(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::Config, msg)
    }

    pub fn refusal(msg: impl Into<String>) -> Self {
        Self::new(LlmErrorKind::Refusal, msg)
    }

    /// Should the bounded adapter retry (max 2) before surfacing?
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            LlmErrorKind::Transient | LlmErrorKind::RateLimited
        )
    }
}
