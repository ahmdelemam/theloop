//! Hooks (phase-02 plan): six high-value events from the Claude Agent SDK.
//! Run in registration order; first `Block`/`Modify`/`Continue` wins.

use std::sync::Arc;

use async_trait::async_trait;
use the_loop_types::Message;

use crate::error::HarnessError;
use crate::state::LoopState;
use crate::tools::spec::{ToolResult, ToolUse};

/// Result of a `pre_tool_use` hook.
#[derive(Debug, Clone, PartialEq)]
pub enum PreToolDecision {
    Continue,
    /// Replace the call's input (e.g. force `--no-color`); revalidated.
    Modify(serde_json::Value),
    /// Refuse the call — becomes an `is_error` result.
    Block(String),
}

/// Result of a `stop` hook (run when the model ends its turn).
#[derive(Debug, Clone, PartialEq)]
pub enum StopDecision {
    /// Let the run finish.
    Allow,
    /// Inject a message and keep looping (capped by `max_stop_hook_retries`).
    Continue(String),
}

/// A hook observer. All methods default to no-ops.
#[async_trait]
pub trait Hook: Send + Sync {
    async fn session_start(&self, _st: &LoopState) -> Result<(), HarnessError> {
        Ok(())
    }
    async fn user_prompt_submit(&self, _msg: &mut Message) -> Result<(), HarnessError> {
        Ok(())
    }
    async fn pre_tool_use(&self, _call: &ToolUse) -> Result<PreToolDecision, HarnessError> {
        Ok(PreToolDecision::Continue)
    }
    async fn post_tool_use(&self, _call: &ToolUse, _res: &ToolResult) -> Result<(), HarnessError> {
        Ok(())
    }
    async fn pre_compact(&self, _st: &LoopState) -> Result<(), HarnessError> {
        Ok(())
    }
    async fn stop(&self, _st: &LoopState) -> Result<StopDecision, HarnessError> {
        Ok(StopDecision::Allow)
    }
}

/// Ordered hook list; side effects run through the runtime (journaled under
/// Restate in Phase 3).
#[derive(Default)]
pub struct HookRegistry {
    hooks: Vec<Arc<dyn Hook>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, hook: Arc<dyn Hook>) {
        self.hooks.push(hook);
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub async fn on_session_start(&self, st: &LoopState) -> Result<(), HarnessError> {
        for hook in &self.hooks {
            hook.session_start(st).await?;
        }
        Ok(())
    }

    pub async fn on_user_prompt_submit(&self, msg: &mut Message) -> Result<(), HarnessError> {
        for hook in &self.hooks {
            hook.user_prompt_submit(msg).await?;
        }
        Ok(())
    }

    /// First decision wins: `Block` → `Modify` → `Continue`.
    pub async fn on_pre_tool_use(&self, call: &ToolUse) -> Result<PreToolDecision, HarnessError> {
        for hook in &self.hooks {
            match hook.pre_tool_use(call).await? {
                decision @ (PreToolDecision::Block(_) | PreToolDecision::Modify(_)) => {
                    return Ok(decision);
                }
                PreToolDecision::Continue => {}
            }
        }
        Ok(PreToolDecision::Continue)
    }

    pub async fn on_post_tool_use(
        &self,
        call: &ToolUse,
        res: &ToolResult,
    ) -> Result<(), HarnessError> {
        for hook in &self.hooks {
            hook.post_tool_use(call, res).await?;
        }
        Ok(())
    }

    pub async fn on_pre_compact(&self, st: &LoopState) -> Result<(), HarnessError> {
        for hook in &self.hooks {
            hook.pre_compact(st).await?;
        }
        Ok(())
    }

    /// First `Continue` wins; otherwise `Allow` (spec §3).
    pub async fn on_stop(&self, st: &LoopState) -> Result<StopDecision, HarnessError> {
        for hook in &self.hooks {
            if let StopDecision::Continue(msg) = hook.stop(st).await? {
                return Ok(StopDecision::Continue(msg));
            }
        }
        Ok(StopDecision::Allow)
    }
}
