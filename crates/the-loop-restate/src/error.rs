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
    if is_terminal(&e) {
        if matches!(e, HarnessError::Cancelled) {
            return TerminalError::new_with_code(409, "cancelled").into();
        }
        TerminalError::new(e.to_string()).into()
    } else {
        HandlerError::from(e)
    }
}

/// Terminal errors are not retried by Restate. Auth, bad requests, and
/// guardrail/config failures are terminal. Transient LLM and IO errors are not.
pub fn is_terminal(e: &HarnessError) -> bool {
    match e {
        HarnessError::Llm(llm) => !matches!(
            llm.kind,
            LlmErrorKind::Transient
                | LlmErrorKind::RateLimited
                | LlmErrorKind::ContextOverflow
                | LlmErrorKind::Other
        ),
        HarnessError::Config(_)
        | HarnessError::Policy(_)
        | HarnessError::Artifacts(_)
        | HarnessError::UnexpectedStop(_)
        | HarnessError::Serde(_)
        | HarnessError::Json(_)
        | HarnessError::Cancelled => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_loop_llm::{LlmError, LlmErrorKind};

    #[test]
    fn terminal_error_no_retry() {
        let auth = HarnessError::Llm(LlmError::new(LlmErrorKind::Auth, "no key"));
        let transient = HarnessError::Llm(LlmError::new(LlmErrorKind::Transient, "later"));
        let rate = HarnessError::Llm(LlmError::new(LlmErrorKind::RateLimited, "429"));
        assert!(is_terminal(&auth));
        assert!(!is_terminal(&transient));
        assert!(!is_terminal(&rate));
        assert!(is_terminal(&HarnessError::Config(
            "max concurrent sessions".into()
        )));
    }
}
