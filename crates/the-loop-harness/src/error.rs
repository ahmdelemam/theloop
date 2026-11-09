//! Harness-level error type.

use the_loop_llm::LlmError;
use the_loop_sandbox::SandboxError;

/// Errors surfaced by the harness. Tool *logical* failures never become
/// `HarnessError` — they are returned to the model as `is_error` tool results
/// (spec §2 principle "errors are observations"); only terminal classes do.
#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("llm: {0}")]
    Llm(#[from] LlmError),
    #[error("sandbox: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("artifacts: {0}")]
    Artifacts(String),
    #[error("permission: {0}")]
    Policy(String),
    #[error("hook: {0}")]
    Hook(String),
    #[error("config: {0}")]
    Config(String),
    #[error("tool: {0}")]
    Tool(String),
    #[error("serde: {0}")]
    Serde(String),
    #[error("json: {0}")]
    Json(String),
    /// A stop reason the harness cannot act on (spec §3: terminal).
    #[error("unexpected stop reason: {0}")]
    UnexpectedStop(String),
    /// The Restate invocation (or an awaited child) was cancelled — durable
    /// futures resolve with the SDK's 409 `cancelled` terminal error
    /// (phase-04 plan §cancel propagation).
    #[error("cancelled")]
    Cancelled,
}
