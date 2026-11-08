//! Model registry: `config/models.yaml` is the single source of truth for
//! model selection (agent-loop-spec §12). Agents reference aliases/roles,
//! never raw provider ids.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::LlmError;

/// Capabilities a model advertises; the harness only sets request fields the
/// model actually supports (spec §12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCaps {
    pub tools: bool,
    pub parallel_tool_calls: bool,
    pub json_schema: bool,
    pub reasoning: bool,
    pub prompt_cache: bool,
}

impl Default for ModelCaps {
    fn default() -> Self {
        Self {
            tools: true,
            parallel_tool_calls: true,
            json_schema: false,
            reasoning: false,
            prompt_cache: false,
        }
    }
}

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PricePerMtok {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

impl PricePerMtok {
    pub fn cost_usd(&self, input: u64, cached_input: u64, output: u64) -> f64 {
        let mtok = |t: u64| t as f64 / 1_000_000.0;
        self.input * mtok(input)
            + self.cached_input * mtok(cached_input)
            + self.output * mtok(output)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub provider: String,
    /// Provider model id, pinned via `the-loop models` at build time.
    pub id: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    #[serde(default)]
    pub supports: ModelCaps,
    pub price_per_mtok: PricePerMtok,
}

/// Role → alias mapping (aliases are the keys of `models`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Roles {
    pub main: String,
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub judge: Option<String>,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub summarizer: Option<String>,
    #[serde(default)]
    pub embedder: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRegistry {
    /// Deterministic ordering (BTreeMap) — registry content reaches prompts
    /// and Restate state (spec §6.1/§8).
    pub models: BTreeMap<String, ModelEntry>,
    pub roles: Roles,
    /// alias → fallback aliases (tried after provider-side retries exhaust).
    pub fallbacks: BTreeMap<String, Vec<String>>,
}

/// What `list_models` returns, provider-agnostic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub context_length: Option<u64>,
    /// Provider-specific capability tags (e.g. supported endpoints).
    pub capabilities: Vec<String>,
}

impl ModelRegistry {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, LlmError> {
        let raw = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            LlmError::config(format!("cannot read {}: {e}", path.as_ref().display()))
        })?;
        Self::from_yaml(&raw)
    }

    pub fn from_yaml(yaml: &str) -> Result<Self, LlmError> {
        let registry: ModelRegistry = serde_yaml::from_str(yaml)
            .map_err(|e| LlmError::config(format!("invalid models.yaml: {e}")))?;
        registry.validate()?;
        Ok(registry)
    }

    /// Startup validation: every role and fallback must resolve to a known
    /// alias, and every fallback target must be a known alias too. Fails fast
    /// on unknown references (spec §12).
    pub fn validate(&self) -> Result<(), LlmError> {
        let role_refs: Vec<(String, String)> = vec![
            ("roles.main".into(), self.roles.main.clone()),
            (
                "roles.planner".into(),
                self.roles.planner.clone().unwrap_or_default(),
            ),
            (
                "roles.judge".into(),
                self.roles.judge.clone().unwrap_or_default(),
            ),
            (
                "roles.worker".into(),
                self.roles.worker.clone().unwrap_or_default(),
            ),
            (
                "roles.summarizer".into(),
                self.roles.summarizer.clone().unwrap_or_default(),
            ),
            (
                "roles.embedder".into(),
                self.roles.embedder.clone().unwrap_or_default(),
            ),
        ];
        for (where_, alias) in role_refs {
            if alias.is_empty() || alias == "null" {
                continue; // optional role left unset
            }
            if !self.models.contains_key(&alias) {
                return Err(LlmError::config(format!(
                    "{where_} references unknown alias `{alias}`"
                )));
            }
        }
        for (alias, fallbacks) in &self.fallbacks {
            if !self.models.contains_key(alias) {
                return Err(LlmError::config(format!(
                    "fallbacks reference unknown alias `{alias}`"
                )));
            }
            for fb in fallbacks {
                if !self.models.contains_key(fb) {
                    return Err(LlmError::config(format!(
                        "fallback for `{alias}` references unknown alias `{fb}`"
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn resolve(&self, alias: &str) -> Result<&ModelEntry, LlmError> {
        self.models
            .get(alias)
            .ok_or_else(|| LlmError::config(format!("unknown model alias `{alias}`")))
    }

    pub fn role(&self, role: &str) -> Result<&ModelEntry, LlmError> {
        let alias = match role {
            "main" => Some(&self.roles.main),
            "planner" => self.roles.planner.as_ref(),
            "judge" => self.roles.judge.as_ref(),
            "worker" => self.roles.worker.as_ref(),
            "summarizer" => self.roles.summarizer.as_ref(),
            "embedder" => self.roles.embedder.as_ref(),
            _ => None,
        }
        .ok_or_else(|| LlmError::config(format!("unknown role `{role}`")))?;
        self.resolve(alias)
    }

    /// Fallback aliases for an alias, in configured order.
    pub fn fallbacks_for(&self, alias: &str) -> &[String] {
        self.fallbacks.get(alias).map(Vec::as_slice).unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
models:
  main:
    provider: commandcode
    id: gpt-5.5
    context_window: 200000
    max_output_tokens: 16000
    supports: { tools: true, parallel_tool_calls: true, json_schema: true, reasoning: true, prompt_cache: true }
    price_per_mtok: { input: 3.0, cached_input: 0.3, output: 15.0 }
  fast:
    provider: openai_compatible
    id: gpt-5-mini
    context_window: 400000
    max_output_tokens: 32000
    supports: { tools: true, parallel_tool_calls: true, json_schema: false, reasoning: false, prompt_cache: false }
    price_per_mtok: { input: 0.25, cached_input: 0.025, output: 2.0 }
roles:
  main: main
  worker: fast
fallbacks:
  main: [fast]
"#;

    #[test]
    fn resolves_roles_and_fallbacks() {
        let reg = ModelRegistry::from_yaml(YAML).unwrap();
        assert_eq!(reg.role("main").unwrap().id, "gpt-5.5");
        assert_eq!(reg.role("worker").unwrap().id, "gpt-5-mini");
        assert_eq!(reg.fallbacks_for("main"), &["fast".to_string()]);
    }

    #[test]
    fn validates_unknown_aliases() {
        let bad = YAML.replace("roles:\n  main: main", "roles:\n  main: nope");
        let err = ModelRegistry::from_yaml(&bad).unwrap_err();
        assert!(
            err.message.contains("unknown alias `nope`"),
            "{}",
            err.message
        );
    }

    #[test]
    fn validates_unknown_fallback_targets() {
        let bad = YAML.replace("fallbacks:\n  main: [fast]", "fallbacks:\n  main: [ghost]");
        let err = ModelRegistry::from_yaml(&bad).unwrap_err();
        assert!(
            err.message.contains("unknown alias `ghost`"),
            "{}",
            err.message
        );
    }

    #[test]
    fn cost_computation() {
        let price = PricePerMtok {
            input: 3.0,
            cached_input: 0.3,
            output: 15.0,
        };
        let cost = price.cost_usd(1_000_000, 500_000, 1_000_000);
        assert!((cost - (3.0 * 1.0 + 0.3 * 0.5 + 15.0 * 1.0)).abs() < 1e-9);
    }
}
