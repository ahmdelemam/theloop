//! `config/llm.yaml` schema. Secrets are env-indirected: the YAML names the
//! env var, the adapter reads it at build time (spec §13).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::LlmError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandCodeConfig {
    /// Env var holding the gateway base URL.
    pub api_url_env: Option<String>,
    /// Env var holding the bearer token.
    pub api_key_env: Option<String>,
}

impl CommandCodeConfig {
    pub fn api_url(&self) -> String {
        match &self.api_url_env {
            Some(var) => std::env::var(var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "https://api.commandcode.ai/provider/v1".to_string()),
            None => "https://api.commandcode.ai/provider/v1".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenAiCompatConfig {
    /// Base URL; must include `/v1` or the provider-specific path.
    pub base_url: String,
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmConfig {
    /// `commandcode` (default) | `openai_compatible`
    pub provider: String,
    #[serde(default)]
    pub commandcode: Option<CommandCodeConfig>,
    #[serde(default)]
    pub openai_compatible: Option<OpenAiCompatConfig>,
}

impl LlmConfig {
    /// Load from a `config/llm.yaml`-shaped file. `THE_LOOP_LLM_PROVIDER`
    /// overrides the `provider` field when it is set.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, LlmError> {
        let raw = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            LlmError::config(format!("cannot read {}: {e}", path.as_ref().display()))
        })?;
        let mut cfg = Self::from_yaml(&raw)?;
        if let Ok(provider) = std::env::var("THE_LOOP_LLM_PROVIDER") {
            if !provider.is_empty() {
                cfg.provider = provider;
            }
        }
        Ok(cfg)
    }

    pub fn from_yaml(yaml: &str) -> Result<Self, LlmError> {
        serde_yaml::from_str(yaml).map_err(|e| LlmError::config(format!("invalid llm.yaml: {e}")))
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: "commandcode".to_string(),
            commandcode: Some(CommandCodeConfig {
                api_url_env: Some("COMMANDCODE_API_URL".into()),
                api_key_env: Some("COMMANDCODE_API_KEY".into()),
            }),
            openai_compatible: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_config() {
        let cfg = LlmConfig::from_yaml(
            "provider: commandcode\ncommandcode:\n  api_url_env: COMMANDCODE_API_URL\n  api_key_env: COMMANDCODE_API_KEY\n",
        )
        .unwrap();
        assert_eq!(cfg.provider, "commandcode");
        assert_eq!(
            cfg.commandcode.unwrap().api_key_env.as_deref(),
            Some("COMMANDCODE_API_KEY")
        );
    }

    #[test]
    fn invalid_yaml_is_config_error() {
        let err = LlmConfig::from_yaml("provider: [unclosed").unwrap_err();
        assert_eq!(err.kind, crate::error::LlmErrorKind::Config);
    }
}
