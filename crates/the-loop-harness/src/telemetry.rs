//! GenAI span fields and process metrics (phase 8).
//!
//! Counters move only when a step actually runs. Restate calls these helpers
//! from inside `ctx.run`, so a replayed journal entry does not count twice.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use the_loop_types::ModelResponse;

#[derive(Debug, Default)]
pub struct Metrics {
    pub input_tokens: AtomicU64,
    pub cached_input_tokens: AtomicU64,
    pub output_tokens: AtomicU64,
    /// Cost in micro-USD (1e-6 USD) so the counter stays an integer.
    pub cost_micro_usd: AtomicU64,
    pub tool_calls: AtomicU64,
    pub tool_errors: AtomicU64,
    pub compactions: AtomicU64,
    pub approvals_pending: AtomicU64,
}

impl Metrics {
    pub fn record_chat(&self, response: &ModelResponse, cost_usd: f64) {
        self.input_tokens
            .fetch_add(response.usage.input_tokens, Ordering::Relaxed);
        self.cached_input_tokens
            .fetch_add(response.usage.cached_input_tokens, Ordering::Relaxed);
        self.output_tokens
            .fetch_add(response.usage.output_tokens, Ordering::Relaxed);
        let micro = (cost_usd.max(0.0) * 1_000_000.0) as u64;
        self.cost_micro_usd.fetch_add(micro, Ordering::Relaxed);
    }

    pub fn record_tool(&self, is_error: bool) {
        self.tool_calls.fetch_add(1, Ordering::Relaxed);
        if is_error {
            self.tool_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_compaction(&self) {
        self.compactions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn approval_pending(&self) {
        self.approvals_pending.fetch_add(1, Ordering::Relaxed);
    }

    pub fn approval_settled(&self) {
        self.approvals_pending.fetch_sub(1, Ordering::Relaxed);
    }

    /// Cached input tokens divided by total input tokens. `0` when no input
    /// has been recorded.
    pub fn cache_hit_ratio(&self) -> f64 {
        let input = self.input_tokens.load(Ordering::Relaxed);
        if input == 0 {
            0.0
        } else {
            self.cached_input_tokens.load(Ordering::Relaxed) as f64 / input as f64
        }
    }
}

/// Attribute map for a `chat` span. Prompt text is not included.
pub fn chat_attributes(
    provider: &str,
    response: &ModelResponse,
    cost_usd: f64,
) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    attrs.insert("gen_ai.operation.name".to_string(), "chat".to_string());
    attrs.insert("gen_ai.provider.name".to_string(), provider.to_string());
    attrs.insert("gen_ai.request.model".to_string(), response.model.clone());
    attrs.insert("gen_ai.response.model".to_string(), response.model.clone());
    attrs.insert(
        "gen_ai.usage.input_tokens".to_string(),
        response.usage.input_tokens.to_string(),
    );
    attrs.insert(
        "gen_ai.usage.output_tokens".to_string(),
        response.usage.output_tokens.to_string(),
    );
    attrs.insert(
        "gen_ai.response.finish_reasons".to_string(),
        format!("{:?}", response.stop_reason),
    );
    attrs.insert(
        "the_loop.cached_input_tokens".to_string(),
        response.usage.cached_input_tokens.to_string(),
    );
    attrs.insert("the_loop.cost_usd".to_string(), cost_usd.to_string());
    attrs
}

pub fn observe_chat(step: &str, provider: &str, response: &ModelResponse, cost_usd: f64) {
    let metrics = global_metrics();
    metrics.record_chat(response, cost_usd);
    if step.starts_with("compact.") || step.starts_with("handoff.") {
        metrics.record_compaction();
    }
    let attrs = chat_attributes(provider, response, cost_usd);
    tracing::info!(
        gen_ai.operation.name = attrs["gen_ai.operation.name"].as_str(),
        gen_ai.provider.name = attrs["gen_ai.provider.name"].as_str(),
        gen_ai.request.model = attrs["gen_ai.request.model"].as_str(),
        gen_ai.response.model = attrs["gen_ai.response.model"].as_str(),
        gen_ai.usage.input_tokens = response.usage.input_tokens,
        gen_ai.usage.output_tokens = response.usage.output_tokens,
        gen_ai.response.finish_reasons = attrs["gen_ai.response.finish_reasons"].as_str(),
        the_loop.cached_input_tokens = response.usage.cached_input_tokens,
        the_loop.cost_usd = cost_usd,
        "chat"
    );
}

pub fn observe_tool(name: &str, call_id: &str, is_error: bool) {
    global_metrics().record_tool(is_error);
    tracing::info!(
        gen_ai.tool.name = name,
        gen_ai.tool.call.id = call_id,
        the_loop.is_error = is_error,
        "execute_tool"
    );
}

static METRICS: std::sync::OnceLock<Metrics> = std::sync::OnceLock::new();

pub fn global_metrics() -> &'static Metrics {
    METRICS.get_or_init(Metrics::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_loop_types::{ContentBlock, Message, StopReason, Usage};

    fn response() -> ModelResponse {
        ModelResponse {
            message: Message::assistant(vec![ContentBlock::text("ok")]),
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 100,
                cached_input_tokens: 40,
                output_tokens: 10,
                ..Usage::default()
            },
            model: "deepseek-v4-pro".into(),
        }
    }

    #[test]
    fn spans_genai_attributes() {
        let attrs = chat_attributes("commandcode", &response(), 0.01);
        assert_eq!(attrs["gen_ai.operation.name"], "chat");
        assert_eq!(attrs["gen_ai.provider.name"], "commandcode");
        assert_eq!(attrs["gen_ai.request.model"], "deepseek-v4-pro");
        assert_eq!(attrs["gen_ai.response.model"], "deepseek-v4-pro");
        assert_eq!(attrs["gen_ai.usage.input_tokens"], "100");
        assert_eq!(attrs["gen_ai.usage.output_tokens"], "10");
        assert_eq!(attrs["the_loop.cached_input_tokens"], "40");
        assert_eq!(attrs["the_loop.cost_usd"], "0.01");
    }

    #[test]
    fn metrics_record_tokens_cost_and_cache_ratio() {
        let metrics = Metrics::default();
        metrics.record_chat(&response(), 0.5);
        metrics.record_tool(false);
        metrics.record_tool(true);
        metrics.record_compaction();
        metrics.approval_pending();
        assert_eq!(metrics.input_tokens.load(Ordering::Relaxed), 100);
        assert_eq!(metrics.cached_input_tokens.load(Ordering::Relaxed), 40);
        assert_eq!(metrics.output_tokens.load(Ordering::Relaxed), 10);
        assert_eq!(metrics.cost_micro_usd.load(Ordering::Relaxed), 500_000);
        assert_eq!(metrics.tool_calls.load(Ordering::Relaxed), 2);
        assert_eq!(metrics.tool_errors.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.compactions.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.approvals_pending.load(Ordering::Relaxed), 1);
        metrics.approval_settled();
        assert_eq!(metrics.approvals_pending.load(Ordering::Relaxed), 0);
        assert!((metrics.cache_hit_ratio() - 0.4).abs() < 1e-9);
    }
}
