//! Limits & budgets (spec §4, §11) — `config/harness.yaml` schema.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use the_loop_llm::PricePerMtok;
use the_loop_types::{Budget, TaskBudget};

use crate::state::LoopState;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_turns: u32,
    pub max_total_tokens: u64,
    pub max_cost_usd: f64,
    pub max_duration_secs: u64,
    pub max_parallel_tools: usize,
    pub turns_per_invocation: u32,
    pub max_stop_hook_retries: u32,
    pub doom_loop_warn: u32,
    pub doom_loop_stop: u32,
    /// Subagent spawn depth cap (phase-04 plan §recursion policy): v1 = 1 —
    /// only the main session agent may spawn.
    pub max_spawn_depth: u32,
    /// Max Judge `Revise` verdicts (or check-failure replans) before the
    /// orchestrated run fails (phase-05 plan §guardrail, default 3).
    pub max_judge_iterations: u32,
    /// Concurrent plan steps in one wave (phase 6). Fixed chunks, not a
    /// sliding window, so replay stays deterministic.
    pub max_parallel_workers: usize,
    /// Token estimate above which the loop writes a handoff and resets
    /// history (spec §6.2, phase 6).
    pub handoff_hard_tokens: u64,
    /// Sessions this worker will run at once (phase 8). Further submits
    /// are rejected.
    pub max_concurrent_sessions: usize,
    /// How long `await_approval` waits before rejecting (phase 9). Default 24h.
    pub approval_timeout_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 50,
            max_total_tokens: 2_000_000,
            max_cost_usd: 10.0,
            max_duration_secs: 86_400,
            max_parallel_tools: 8,
            turns_per_invocation: 10,
            max_stop_hook_retries: 3,
            doom_loop_warn: 3,
            doom_loop_stop: 5,
            max_spawn_depth: 1,
            max_judge_iterations: 3,
            max_parallel_workers: 4,
            handoff_hard_tokens: 200_000,
            max_concurrent_sessions: 32,
            approval_timeout_secs: 86_400,
        }
    }
}

/// Admit `session` into the worker's active set. Already-admitted ids
/// (segment resume, replay of the same session) do not take a second slot.
pub fn admit_session(
    active: &mut std::collections::BTreeSet<String>,
    session: &str,
    max: usize,
) -> bool {
    if active.contains(session) {
        return true;
    }
    if active.len() >= max {
        return false;
    }
    active.insert(session.to_string());
    true
}

/// Why the loop wrapped up (spec §4 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopTrigger {
    MaxTurns,
    MaxTotalTokens,
    MaxCostUsd,
    MaxDuration,
    DoomLoop,
}

impl StopTrigger {
    pub fn describe(&self) -> &'static str {
        match self {
            StopTrigger::MaxTurns => "maximum turn count reached",
            StopTrigger::MaxTotalTokens => "token budget exhausted",
            StopTrigger::MaxCostUsd => "cost budget exhausted",
            StopTrigger::MaxDuration => "time budget exhausted",
            StopTrigger::DoomLoop => "same tool calls repeated too many times",
        }
    }
}

impl Limits {
    /// Apply a task budget as a ceiling: every `Some` dimension lowers the
    /// current limit and never raises it, so a caller can only shorten a run.
    pub fn cap_with(&mut self, budget: &TaskBudget) {
        if let Some(v) = budget.max_turns {
            self.max_turns = self.max_turns.min(v);
        }
        if let Some(v) = budget.max_total_tokens {
            self.max_total_tokens = self.max_total_tokens.min(v);
        }
        if let Some(v) = budget.max_cost_usd {
            self.max_cost_usd = self.max_cost_usd.min(v);
        }
        if let Some(v) = budget.max_duration_secs {
            self.max_duration_secs = self.max_duration_secs.min(v);
        }
    }

    /// Hard-ceiling check at the top of each turn (spec §4). `now` comes from
    /// `rt.now()` so replays are deterministic.
    pub fn check(
        &self,
        st: &LoopState,
        now: DateTime<Utc>,
        price: &PricePerMtok,
    ) -> Option<StopTrigger> {
        if st.doom.is_stopped() {
            return Some(StopTrigger::DoomLoop);
        }
        if st.turn >= self.max_turns {
            return Some(StopTrigger::MaxTurns);
        }
        if st.total_tokens() >= self.max_total_tokens {
            return Some(StopTrigger::MaxTotalTokens);
        }
        let cost = price.cost_usd(
            st.usage.input_tokens,
            st.usage.cached_input_tokens,
            st.usage.output_tokens,
        );
        if cost >= self.max_cost_usd {
            return Some(StopTrigger::MaxCostUsd);
        }
        let elapsed = now.signed_duration_since(st.started_at).num_seconds();
        if elapsed >= self.max_duration_secs as i64 {
            return Some(StopTrigger::MaxDuration);
        }
        None
    }
}

/// The limits a session actually runs under: `base` capped by the task budget
/// carried on the state (`None` budget = `base` unchanged).
pub fn limits_for_state(base: &Limits, st: &LoopState) -> Limits {
    let mut limits = base.clone();
    if let Some(budget) = st.budget.as_ref() {
        limits.cap_with(budget);
    }
    limits
}

/// Split the remaining session budget into the slice a child may spend
/// (phase-04 §budgets): turns/tokens/cost still available to the parent.
pub fn budget_slice(limits: &Limits, st: &LoopState, cost_so_far: f64) -> Budget {
    Budget {
        turns: limits.max_turns.saturating_sub(st.turn),
        max_total_tokens: limits.max_total_tokens.saturating_sub(st.total_tokens()),
        max_cost_usd: (limits.max_cost_usd - cost_so_far).max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(turn: u32, tokens: u64) -> LoopState {
        let mut st = LoopState::new("s", "a", Utc::now());
        st.turn = turn;
        st.usage.input_tokens = tokens;
        st
    }

    #[test]
    fn cap_with_lowers_but_never_raises() {
        let base = Limits::default();
        let mut lowered = base.clone();
        lowered.cap_with(&TaskBudget {
            max_turns: Some(5),
            max_total_tokens: Some(1_000),
            max_cost_usd: Some(0.25),
            max_duration_secs: Some(60),
        });
        assert_eq!(lowered.max_turns, 5);
        assert_eq!(lowered.max_total_tokens, 1_000);
        assert_eq!(lowered.max_cost_usd, 0.25);
        assert_eq!(lowered.max_duration_secs, 60);

        let mut generous = base.clone();
        generous.cap_with(&TaskBudget {
            max_turns: Some(9_999),
            max_total_tokens: Some(9_000_000),
            max_cost_usd: Some(99.0),
            max_duration_secs: Some(999_999),
        });
        assert_eq!(generous.max_turns, base.max_turns);
        assert_eq!(generous.max_total_tokens, base.max_total_tokens);
        assert_eq!(generous.max_cost_usd, base.max_cost_usd);
        assert_eq!(generous.max_duration_secs, base.max_duration_secs);

        let mut untouched = base.clone();
        untouched.cap_with(&TaskBudget::default());
        assert_eq!(untouched.max_turns, base.max_turns);
    }

    #[test]
    fn capped_limits_stop_the_loop() {
        let price = PricePerMtok {
            input: 3.0,
            cached_input: 0.3,
            output: 15.0,
        };
        let mut limits = Limits {
            max_total_tokens: 1_000_000,
            ..Default::default()
        };
        limits.cap_with(&TaskBudget {
            max_total_tokens: Some(100),
            ..Default::default()
        });
        let st = state(1, 120);
        assert_eq!(
            limits.check(&st, Utc::now(), &price),
            Some(StopTrigger::MaxTotalTokens)
        );
    }

    #[test]
    fn limits_for_state_caps_with_the_task_budget() {
        let base = Limits::default();
        let mut st = LoopState::new("s", "a", Utc::now());
        assert_eq!(
            limits_for_state(&base, &st).max_total_tokens,
            base.max_total_tokens
        );
        st.budget = Some(TaskBudget {
            max_turns: Some(2),
            max_total_tokens: Some(100),
            ..Default::default()
        });
        let capped = limits_for_state(&base, &st);
        assert_eq!(capped.max_turns, 2);
        assert_eq!(capped.max_total_tokens, 100);
        assert_eq!(capped.max_cost_usd, base.max_cost_usd);
    }

    #[test]
    fn budget_slice_subtracts_usage_and_floors_at_zero() {
        let mut st = LoopState::new("s", "a", Utc::now());
        st.turn = 4;
        st.usage.input_tokens = 100;
        st.usage.output_tokens = 50;
        let limits = Limits {
            max_turns: 10,
            max_total_tokens: 1_000,
            max_cost_usd: 2.0,
            ..Default::default()
        };
        let slice = budget_slice(&limits, &st, 0.5);
        assert_eq!(slice.turns, 6);
        assert_eq!(slice.max_total_tokens, 850);
        assert!((slice.max_cost_usd - 1.5).abs() < 1e-9);

        let exhausted = budget_slice(&limits, &st, 9.0);
        assert_eq!(exhausted.max_cost_usd, 0.0);
        assert_eq!(exhausted.turns, 6);
    }

    #[test]
    fn checks_each_budget() {
        let price = PricePerMtok {
            input: 3.0,
            cached_input: 0.3,
            output: 15.0,
        };
        let limits = Limits {
            max_turns: 10,
            max_total_tokens: 2_000_000,
            max_cost_usd: 1.0,
            max_duration_secs: 3600,
            ..Default::default()
        };
        let now = Utc::now();

        let mut st = state(0, 0);
        assert_eq!(limits.check(&st, now, &price), None);

        st.turn = 10;
        assert_eq!(limits.check(&st, now, &price), Some(StopTrigger::MaxTurns));
        st.turn = 5;

        st.usage.input_tokens = 2_000_000;
        assert_eq!(
            limits.check(&st, now, &price),
            Some(StopTrigger::MaxTotalTokens)
        );
        st.usage.input_tokens = 0;

        // 400k input tokens at $3/Mtok = $1.2 ≥ $1.0 budget.
        st.usage.input_tokens = 400_000;
        assert_eq!(
            limits.check(&st, now, &price),
            Some(StopTrigger::MaxCostUsd)
        );
    }

    #[test]
    fn guardrail_max_concurrent_sessions() {
        let mut active = std::collections::BTreeSet::new();
        assert!(super::admit_session(&mut active, "a", 1));
        assert!(super::admit_session(&mut active, "a", 1));
        assert!(!super::admit_session(&mut active, "b", 1));
        active.remove("a");
        assert!(super::admit_session(&mut active, "b", 1));
    }
}
