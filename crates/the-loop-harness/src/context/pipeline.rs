//! `ContextPipeline::prepare` — the deterministic request builder
//! (phase-02 plan stages 1–3; spec §6.1 layout).

use std::sync::Arc;

use the_loop_llm::{ModelCaps, ModelRequest, ToolChoice};
use the_loop_types::ContentBlock;

use crate::artifacts::ArtifactStore;
use crate::config::AgentProfile;
use crate::context::budget::TokenBudget;
use crate::context::compact::clear_tool_results;
use crate::error::HarnessError;
use crate::limits::Limits;
use crate::state::LoopState;
use crate::tools::registry::ToolRegistry;

/// Fraction of the usable window at which stage 2 (clearing) kicks in
/// (phase-02 plan stage 1 thresholds).
pub const CLEAR_THRESHOLD: f64 = 0.60;

/// Base per-turn output budget; doubled once on truncation retry, capped by
/// model caps (spec §4 MaxTokens row).
pub const BASE_OUTPUT_TOKENS: u32 = 4_096;

/// Request assembly pipeline (stages 1–3 in Phase 2).
#[derive(Clone)]
pub struct ContextPipeline {
    budget: TokenBudget,
    limits: Limits,
    /// Tool results older than this many turns get cleared (default 5).
    clear_after_turns: u32,
    artifacts: Arc<dyn ArtifactStore>,
    scratchpad_excerpt_chars: usize,
    /// Model capability flags (parallel_tool_calls/prompt_cache decisions).
    _caps: ModelCaps,
}

impl ContextPipeline {
    pub fn new(
        caps: &ModelCaps,
        context_window: u64,
        max_output_tokens: u32,
        limits: Limits,
        artifacts: Arc<dyn ArtifactStore>,
    ) -> Self {
        Self {
            budget: TokenBudget::new(context_window, max_output_tokens),
            limits,
            clear_after_turns: 5,
            artifacts,
            scratchpad_excerpt_chars: 400,
            _caps: caps.clone(),
        }
    }

    /// Tests: lower the clearing cadence threshold.
    pub fn with_clear_after_turns(mut self, turns: u32) -> Self {
        self.clear_after_turns = turns;
        self
    }

    pub fn budget(&self) -> &TokenBudget {
        &self.budget
    }

    /// Stage 1 + 2 + 3, then the request (spec §6.1). Deterministic: the
    /// system prompt is taken from state (frozen at session start) and only
    /// the last message changes (tail reminder).
    pub fn prepare(
        &self,
        st: &mut LoopState,
        registry: &ToolRegistry,
        agent: &AgentProfile,
    ) -> Result<ModelRequest, HarnessError> {
        // Stage 1: budget check.
        let used = self.budget.current_tokens(st);
        let threshold = (self.budget.window() as f64 * CLEAR_THRESHOLD) as u64;
        // Stage 2: clear in batches (not every turn) so the prefix stays
        // stable between clearings.
        if used >= threshold && st.turn.saturating_sub(st.last_clear_turn) >= self.clear_after_turns
        {
            clear_tool_results(st, self.artifacts.as_ref(), self.clear_after_turns)?;
            st.last_clear_turn = st.turn;
        }
        // Stage 3: scratchpad flush + tail reminder.
        self.flush_scratchpad(st)?;

        let mut messages = st.messages.clone();
        let tail = self.tail_reminder(st);
        if let Some(last) = messages.last_mut() {
            last.content.push(ContentBlock::text(tail));
        }

        // Strip Reasoning blocks whose provider differs from this request's
        // provider (spec §2 rule — adapters also do this; harness-side strip
        // keeps mock-based tests honest and is defense in depth).
        for msg in &mut messages {
            msg.content.retain(|block| match block {
                ContentBlock::Reasoning { provider, .. } => provider == &agent.model_provider,
                _ => true,
            });
        }

        let max_output = if st.max_tokens_retry > 0 {
            (BASE_OUTPUT_TOKENS * 2).min(agent.max_output_tokens)
        } else {
            BASE_OUTPUT_TOKENS.min(agent.max_output_tokens)
        };

        let mut req = ModelRequest::new(&agent.model_id, st.system_prompt.clone())
            .with_messages(messages)
            .with_tools(registry.wire_tools(agent.tools.as_deref()))
            .with_max_output_tokens(max_output);
        req.tool_choice = ToolChoice::Auto;
        req.parallel_tool_calls = agent.caps.parallel_tool_calls.then_some(true);
        if agent.caps.prompt_cache {
            req.cache_key = Some(st.session_id.clone());
        }
        Ok(req)
    }

    /// Wrap-up request: same tail mechanics, no tools, one injected prompt.
    pub fn prepare_wrapup(
        &self,
        st: &mut LoopState,
        agent: &AgentProfile,
        prompt: String,
    ) -> Result<ModelRequest, HarnessError> {
        self.flush_scratchpad(st)?;
        let mut messages = st.messages.clone();
        messages.push(the_loop_types::Message::user(prompt));
        let tail = self.tail_reminder(st);
        if let Some(last) = messages.last_mut() {
            last.content.push(ContentBlock::text(tail));
        }
        let mut req = ModelRequest::new(&agent.model_id, st.system_prompt.clone())
            .with_messages(messages)
            .with_max_output_tokens(BASE_OUTPUT_TOKENS.min(agent.max_output_tokens));
        req.tool_choice = ToolChoice::None;
        if agent.caps.prompt_cache {
            req.cache_key = Some(st.session_id.clone());
        }
        Ok(req)
    }

    /// Stage 3a: append one deterministic progress line to the scratchpad.
    /// Never timestamps — replay determinism (spec §8).
    fn flush_scratchpad(&self, st: &LoopState) -> Result<(), HarnessError> {
        let tools_this_turn = st
            .messages
            .iter()
            .zip(st.message_turn.iter())
            .filter(|(_, t)| **t == st.turn)
            .flat_map(|(msg, _)| {
                msg.content.iter().filter_map(|b| match b {
                    ContentBlock::ToolUse { name, .. } => Some(name.clone()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join(", ");
        let line = if tools_this_turn.is_empty() {
            format!("turn {}: no tool calls", st.turn)
        } else {
            format!("turn {}: tools [{tools_this_turn}]", st.turn)
        };
        self.artifacts.append_scratchpad(&st.session_id, &line)
    }

    /// Stage 3b: `<system-reminder>` block for the newest message — todos,
    /// scratchpad pointer + excerpt, budget left. NEVER the system prompt
    /// (spec §6.1: per-turn data invalidates the whole cache every turn).
    fn tail_reminder(&self, st: &LoopState) -> String {
        let mut out = String::from("<system-reminder>\n");
        if !st.todos.is_empty() {
            out.push_str("todos:\n");
            for todo in &st.todos {
                let mark = match todo.status.as_str() {
                    "done" => "[x]",
                    "in_progress" => "[~]",
                    _ => "[ ]",
                };
                out.push_str(&format!("{mark} {}\n", todo.text));
            }
        }
        out.push_str(&format!(
            "scratchpad: {}\n",
            self.artifacts.scratchpad_path(&st.session_id)
        ));
        if let Ok(Some(excerpt)) = self
            .artifacts
            .scratchpad_tail(&st.session_id, self.scratchpad_excerpt_chars)
        {
            if !excerpt.trim().is_empty() {
                out.push_str(&format!("latest progress: {excerpt}\n"));
            }
        }
        out.push_str(&format!(
            "budget left: turn {}/{}, ~{} tokens used of {}\n",
            st.turn + 1,
            self.limits.max_turns,
            st.total_tokens(),
            self.limits.max_total_tokens
        ));
        out.push_str("</system-reminder>");
        out
    }
}
