//! Provider factory: `config/llm.yaml` → `Arc<dyn LlmProvider>`.

use std::sync::Arc;

use crate::adapters::{CommandCodeProvider, OpenAiCompatibleProvider};
use crate::config::LlmConfig;
use crate::error::LlmError;
use crate::provider::LlmProvider;

pub fn build_provider(cfg: &LlmConfig) -> Result<Arc<dyn LlmProvider>, LlmError> {
    match cfg.provider.as_str() {
        "commandcode" => {
            let cc = cfg.commandcode.clone().ok_or_else(|| {
                LlmError::config("provider is `commandcode` but no `commandcode:` section")
            })?;
            Ok(Arc::new(CommandCodeProvider::from_config(&cc)?))
        }
        "openai_compatible" => {
            let oai = cfg.openai_compatible.clone().ok_or_else(|| {
                LlmError::config(
                    "provider is `openai_compatible` but no `openai_compatible:` section",
                )
            })?;
            Ok(Arc::new(OpenAiCompatibleProvider::from_config(&oai)?))
        }
        other => Err(LlmError::config(format!(
            "unknown provider `{other}` (supported: commandcode, openai_compatible)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_rejects_unknown_provider() {
        let cfg = LlmConfig {
            provider: "nosuchprovider".into(),
            ..Default::default()
        };
        let err = build_provider(&cfg).unwrap_err();
        assert!(
            err.message.contains("unknown provider `nosuchprovider`"),
            "{}",
            err.message
        );
    }

    #[test]
    fn factory_resolves_commandcode_config() {
        // Env unset → error must point at the missing key, proving the
        // factory reached the adapter constructor.
        let cfg = LlmConfig::default();
        let err = build_provider(&cfg).unwrap_err();
        assert!(
            err.message.contains("COMMANDCODE_API_KEY"),
            "{}",
            err.message
        );
    }
}
