//! Agent definitions for subagent spawning (phase-04 plan §agents.yaml).
//!
//! `config/agents.yaml` carries BOTH loop profiles (`main`) and spawnable
//! subagent definitions (`explore`, `implement`, `general`). [`AgentConfig`]
//! is the phase-04 loader: entries with a `description` are spawnable; the
//! tool allow/deny lists are validated against the [`ToolRegistry`] at
//! startup so a YAML typo fails fast, never at spawn time.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use the_loop_types::WorkspaceMode;

use crate::error::HarnessError;
use crate::permissions::{PermissionMode, PermissionPolicy};
use crate::tools::registry::ToolRegistry;

/// Default report cap (phase-04 plan: summaries ≤ `report_max_tokens`).
pub const DEFAULT_REPORT_MAX_TOKENS: usize = 2000;

/// One spawnable agent definition (phase-04 plan §agents.yaml).
#[derive(Debug, Clone)]
pub struct AgentDefinition {
    /// Shown to the parent model in the `spawn_subagent` schema enum.
    pub description: String,
    /// Model alias from `config/models.yaml`.
    pub model: String,
    /// Short system prompt (`config/prompts/{agent}.md`).
    pub system_prompt_file: String,
    /// Workspace mode (SharedReadOnly | Shared | Isolated).
    pub workspace: WorkspaceMode,
    /// Tools the child may use (explicit allowlist — never "all tools").
    pub allow: Vec<String>,
    /// Tools the child must NOT use (deny wins over allow).
    pub deny: Vec<String>,
    /// Child loop turn cap (phase-04 plan §recursion policy).
    pub max_turns: u32,
    /// Summary cap in tokens (chars, approximating tokens).
    pub report_max_tokens: usize,
}

impl AgentDefinition {
    /// The child's OWN policy (before intersecting the parent snapshot):
    /// allow rules + deny rules, `ReadOnly` mode for `SharedReadOnly`.
    pub fn policy(&self) -> PermissionPolicy {
        let mut p = PermissionPolicy::default();
        for rule in &self.allow {
            // Rule strings come from config; a bad pattern is a config error
            // surfaced by [`AgentConfig::validate`] — keep going here.
            if let Ok(next) = p.clone().allow_rule(rule) {
                p = next;
            }
        }
        for rule in &self.deny {
            if let Ok(next) = p.clone().deny_rule(rule) {
                p = next;
            }
        }
        if self.workspace == WorkspaceMode::SharedReadOnly {
            p = p.with_mode(PermissionMode::ReadOnly);
        }
        p
    }

    /// [`AgentDefinition::policy`] plus an explicit deny rule for every
    /// registered tool NOT in the allow/deny lists, so an unallowed call
    /// reads "denied by policy" (phase-04 plan §tests) instead of surfacing
    /// as an unknown-tool error. `spawn_subagent` is always denied (v1
    /// recursion policy).
    pub fn policy_denying_others(&self, registry: &ToolRegistry) -> PermissionPolicy {
        let mut p = self.policy();
        for name in registry.names() {
            if name == "spawn_subagent" {
                continue;
            }
            if !self.allow.iter().any(|a| a == &name) && !self.deny.iter().any(|d| d == &name) {
                if let Ok(next) = p.clone().deny_rule(&name) {
                    p = next;
                }
            }
        }
        if let Ok(next) = p.clone().deny_rule("spawn_subagent") {
            p = next;
        }
        p
    }
}

/// Spawnable agent registry loaded from `config/agents.yaml` (phase-04 plan).
#[derive(Debug, Clone, Default)]
pub struct AgentConfig {
    pub agents: BTreeMap<String, AgentDefinition>,
}

impl AgentConfig {
    /// Load `config/agents.yaml`; entries WITHOUT a `description` are loop
    /// profiles (`main`), not spawn targets.
    pub fn load(path: &Path) -> Result<Self, HarnessError> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| HarnessError::Config(format!("read config/agents.yaml: {e}")))?;
        Self::from_yaml(&raw)
    }

    pub fn from_yaml(raw: &str) -> Result<Self, HarnessError> {
        let yaml: AgentsYaml = serde_yaml::from_str(raw)
            .map_err(|e| HarnessError::Config(format!("invalid agents.yaml: {e}")))?;
        Self::from_yaml_entries(&yaml)
    }

    /// Convert the raw YAML entries into spawnable definitions (loop
    /// profiles without a `description` — e.g. `main` — are skipped).
    pub fn from_yaml_entries(entries: &AgentsYaml) -> Result<Self, HarnessError> {
        let mut agents = BTreeMap::new();
        for (name, entry) in &entries.agents {
            // Loop profiles (main) carry no description — not spawnable.
            let Some(description) = entry.description.as_deref() else {
                continue;
            };
            let model = entry.model.clone().ok_or_else(|| {
                HarnessError::Config(format!("agent `{name}`: missing `model` alias"))
            })?;
            let system_prompt_file = entry.system_prompt_file.clone().ok_or_else(|| {
                HarnessError::Config(format!("agent `{name}`: missing `system_prompt_file`"))
            })?;
            let (allow, deny) = entry.tools.allow_deny();
            let max_turns = entry.max_turns.ok_or_else(|| {
                HarnessError::Config(format!("agent `{name}`: missing `max_turns`"))
            })?;
            let report_max_tokens = entry.report_max_tokens.unwrap_or(DEFAULT_REPORT_MAX_TOKENS);
            let workspace = entry.workspace.unwrap_or_default();
            if workspace == WorkspaceMode::Isolated {
                // Phase 6 merge-back is not implemented yet; refuse at load so
                // nobody depends on a half-built mode by accident.
                return Err(HarnessError::Config(format!(
                    "agent `{name}`: `isolated` workspace lands in Phase 6 (use shared/shared_read_only)"
                )));
            }
            agents.insert(
                name.clone(),
                AgentDefinition {
                    description: description.to_string(),
                    model,
                    system_prompt_file,
                    workspace,
                    allow,
                    deny,
                    max_turns,
                    report_max_tokens,
                },
            );
        }
        Ok(Self { agents })
    }

    pub fn definition(&self, agent_type: &str) -> Option<&AgentDefinition> {
        self.agents.get(agent_type)
    }

    /// Sorted agent types for the `spawn_subagent` schema enum (deterministic
    /// wire order, spec §8).
    pub fn spawnable_types(&self) -> Vec<String> {
        self.agents.keys().cloned().collect()
    }

    /// Startup validation (fail fast on tool-name typos): every allow/deny
    /// entry must name a registered tool. `spawn_subagent` is always a valid
    /// deny target (children deny it; the tool exists on the parent only).
    pub fn validate(&self, registry: &ToolRegistry) -> Result<(), HarnessError> {
        let known: Vec<String> = {
            let mut names = registry.names();
            names.push("spawn_subagent".to_string());
            names
        };
        for (name, def) in &self.agents {
            for tool in def.allow.iter().chain(def.deny.iter()) {
                if !known.iter().any(|k| k == tool) {
                    return Err(HarnessError::Config(format!(
                        "agent `{name}`: unknown tool `{tool}` (known: {})",
                        known.join(", ")
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Raw `config/agents.yaml` shape. One schema serves both loop profiles and
/// subagent definitions; `tools` accepts either an allowlist or
/// `{allow, deny}` (phase-04 plan).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentsYaml {
    pub agents: BTreeMap<String, AgentYamlEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentYamlEntry {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub system_prompt_file: Option<String>,
    #[serde(default)]
    pub workspace: Option<WorkspaceMode>,
    #[serde(default)]
    pub tools: ToolsEntry,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub report_max_tokens: Option<usize>,
}

/// `tools: [a, b]` (legacy allowlist) or `tools: {allow: [...], deny: [...]}`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(untagged)]
pub enum ToolsEntry {
    #[default]
    None,
    List(Vec<String>),
    Policy {
        #[serde(default)]
        allow: Vec<String>,
        #[serde(default)]
        deny: Vec<String>,
    },
}

impl ToolsEntry {
    /// (allow, deny) — a bare list is an allowlist with an empty deny side.
    pub fn allow_deny(&self) -> (Vec<String>, Vec<String>) {
        match self {
            ToolsEntry::None => (Vec::new(), Vec::new()),
            ToolsEntry::List(allow) => (allow.clone(), Vec::new()),
            ToolsEntry::Policy { allow, deny } => (allow.clone(), deny.clone()),
        }
    }
}

/// Shared handle used by the registry's durable dispatch path (phase-04
/// plan: `spawn_subagent` needs the agent definitions, the parent limits
/// for budget slicing, and the parent price for cost accounting).
#[derive(Debug, Clone)]
pub struct SpawnToolConfig {
    pub agents: Arc<AgentConfig>,
    pub limits: crate::limits::Limits,
    pub price: the_loop_llm::PricePerMtok,
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
agents:
  main:
    model: main
    system_prompt_file: config/prompts/main.md
  explore:
    description: "Read-only exploration"
    model: fast
    system_prompt_file: config/prompts/explore.md
    workspace: shared_read_only
    tools:
      allow: [read_file, glob_search, grep, load_skill]
      deny: [write_file, spawn_subagent]
    max_turns: 20
    report_max_tokens: 2000
  implement:
    description: "Write and edit code"
    model: fast
    system_prompt_file: config/prompts/implement.md
    workspace: shared
    tools:
      allow: [read_file, edit_file, write_file, glob_search, grep, shell]
      deny: [spawn_subagent]
    max_turns: 40
"#;

    #[test]
    fn loads_spawnable_agents_only() {
        let cfg = AgentConfig::from_yaml(YAML).unwrap();
        assert_eq!(cfg.spawnable_types(), vec!["explore", "implement"]);
        let explore = cfg.definition("explore").unwrap();
        assert_eq!(explore.workspace, WorkspaceMode::SharedReadOnly);
        assert_eq!(
            explore.allow,
            vec!["read_file", "glob_search", "grep", "load_skill"]
        );
        assert_eq!(explore.deny, vec!["write_file", "spawn_subagent"]);
        assert_eq!(explore.max_turns, 20);
        assert_eq!(explore.report_max_tokens, 2000);
        assert_eq!(
            cfg.definition("implement").unwrap().report_max_tokens,
            DEFAULT_REPORT_MAX_TOKENS
        );
    }

    #[test]
    fn legacy_allowlist_tools_entry() {
        let cfg = AgentConfig::from_yaml(
            "agents:\n  x:\n    description: d\n    model: fast\n    \
             system_prompt_file: p.md\n    tools: [read_file, grep]\n    max_turns: 5\n",
        )
        .unwrap();
        let def = cfg.definition("x").unwrap();
        assert_eq!(def.allow, vec!["read_file", "grep"]);
        assert!(def.deny.is_empty());
    }

    #[test]
    fn rejects_isolated_workspace_in_v1() {
        let err = AgentConfig::from_yaml(
            "agents:\n  x:\n    description: d\n    model: fast\n    \
             system_prompt_file: p.md\n    workspace: isolated\n    max_turns: 5\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("Phase 6"));
    }

    #[test]
    fn read_only_policy_for_shared_read_only() {
        let cfg = AgentConfig::from_yaml(YAML).unwrap();
        let p = cfg.definition("explore").unwrap().policy();
        assert_eq!(p.mode(), PermissionMode::ReadOnly);
    }

    #[test]
    fn validate_unknown_tool_fails() {
        let cfg = AgentConfig::from_yaml(
            "agents:\n  x:\n    description: d\n    model: fast\n    \
             system_prompt_file: p.md\n    tools:\n      allow: [read_file, not_a_tool]\n    \
             max_turns: 5\n",
        )
        .unwrap();
        let skills = crate::tools::SkillsIndex::default();
        let registry = ToolRegistry::builtin(Arc::new(skills));
        let err = cfg.validate(&registry).unwrap_err();
        assert!(err.to_string().contains("unknown tool `not_a_tool`"));
        // spawn_subagent is always a valid deny target.
        let cfg2 = AgentConfig::from_yaml(
            "agents:\n  x:\n    description: d\n    model: fast\n    \
             system_prompt_file: p.md\n    tools:\n      deny: [spawn_subagent]\n    \
             max_turns: 5\n",
        )
        .unwrap();
        cfg2.validate(&registry).unwrap();
    }
}
