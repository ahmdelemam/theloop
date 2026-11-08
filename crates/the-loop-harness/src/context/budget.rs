//! Stage 1: usage-based token accounting (spec §6.2).

use crate::state::LoopState;
use crate::tools::output::CHARS_PER_TOKEN;

/// Budget derived from model registry values, never hard-coded (phase-02 plan).
#[derive(Debug, Clone)]
pub struct TokenBudget {
    /// Full context window from the model registry.
    pub context_window: u64,
    /// Tokens reserved for the response.
    pub reserve_output: u64,
}

impl TokenBudget {
    pub fn new(context_window: u64, max_output_tokens: u32) -> Self {
        Self {
            context_window,
            reserve_output: u64::from(max_output_tokens),
        }
    }

    /// Budget usable for the prompt (spec §6.2 thresholds divide this).
    pub fn window(&self) -> u64 {
        self.context_window.saturating_sub(self.reserve_output)
    }

    /// Provider-reported input of the last call + chars/4 of what was appended
    /// since (phase-02 plan stage 1).
    pub fn current_tokens(&self, st: &LoopState) -> u64 {
        let delta_chars: usize = st.messages[st.last_call_len..]
            .iter()
            .map(|m| serde_json::to_string(m).map(|s| s.len()).unwrap_or(0))
            .sum();
        st.last_input_tokens + (delta_chars / CHARS_PER_TOKEN) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use the_loop_types::{Message, Usage};

    #[test]
    fn window_subtracts_output_reserve() {
        let budget = TokenBudget::new(1000, 200);
        assert_eq!(budget.window(), 800);
    }

    #[test]
    fn current_tokens_uses_provider_usage_plus_delta() {
        let mut st = LoopState::new("s", "a", Utc::now());
        st.usage = Usage::default();
        st.last_input_tokens = 500;
        st.last_call_len = 1;
        st.messages = vec![
            Message::user("first"),
            Message::assistant(vec![the_loop_types::ContentBlock::text("hello world")]),
        ];
        let budget = TokenBudget {
            context_window: 10_000,
            reserve_output: 1_000,
        };
        let tokens = budget.current_tokens(&st);
        assert!(tokens >= 500, "{tokens}");
    }
}
