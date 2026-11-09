//! Harness → Restate error mapping (phase-03 plan error table).
//!
//! Restate semantics: a `HandlerError` wrapping a plain `StdError` is
//! *retryable* (the invocation retries forever by default); a
//! [`TerminalError`] stops retries immediately. Config/auth/bad-request
//! failures must be terminal — retrying them can never help.

use restate_sdk::prelude::{HandlerError, TerminalError};
use the_loop_harness::HarnessError;
use the_loop_llm::LlmErrorKind;

/// Map a harness error to the Restate error model.
///
/// - LLM `Auth`/`BadRequest`/`Config`/`Unsupported`/`Refusal` → terminal.
/// - Config/policy/artifact/serde/unexpected-stop → terminal.
/// - LLM transient/rate-limit, sandbox infra, IO, hooks → retryable (the
///   journal replays; `ctx.run` steps return journaled results).
pub fn harness_to_handler(e: HarnessError) -> HandlerError {
    match &e {
        HarnessError::Llm(llm) => match llm.kind {
            LlmErrorKind::Auth
            | LlmErrorKind::BadRequest
            | LlmErrorKind::Unsupported
            | LlmErrorKind::Config
            | LlmErrorKind::Refusal => TerminalError::new(e.to_string()).into(),
            _ => HandlerError::from(e),
        },
        HarnessError::Config(_)
        | HarnessError::Policy(_)
        | HarnessError::Artifacts(_)
        | HarnessError::UnexpectedStop(_)
        | HarnessError::Serde(_)
        | HarnessError::Json(_) => TerminalError::new(e.to_string()).into(),
        // Cancellation (409 from the SDK) mirrors it: a terminal error the
        // server records as cancelled, never retried.
        HarnessError::Cancelled => {
            restate_sdk::prelude::TerminalError::new_with_code(409, "cancelled").into()
        }
        _ => HandlerError::from(e),
    }
}
