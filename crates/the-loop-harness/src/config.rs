//! Config loading: YAML files under `config/`, then `THE_LOOP__*` env
//! overrides (figment). `config/prompts/{agent}.md`, AGENTS.md, and the
//! skills index are assembled into the system prompt.

use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Serialized};
use serde::Deserialize;
use the_loop_llm::{ModelCaps, ModelRegistry, PricePerMtok};
use the_loop_sandbox::{SandboxConfig, SandboxNetwork};

use crate::agents::{AgentsYaml, ToolsEntry};
use crate::error::HarnessError;
use crate::limits::Limits;
use crate::tools::skills::SkillsIndex;

/// `config/harness.yaml` + `config/sandbox.yaml` + `config/agents.yaml`.
#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub limits: Limits,
    pub sandbox: SandboxConfig,
    pub agents: AgentsYaml,
}

/// Resolved agent profile: system prompt assembled once per session,
/// byte-stable across turns (phase-02 plan).
#[derive(Debug, Clone)]
pub struct AgentProfile {
    pub name: String,
    pub model_alias: String,
    pub model_id: String,
    pub model_provider: String,
    pub caps: ModelCaps,
    /// Context window (tokens) — drives the stage-1 budget.
    pub context_window: u64,
    /// Max output tokens — caps request budgets and the truncation retry.
    pub max_output_tokens: u32,
    pub price: PricePerMtok,
    pub system_prompt: String,
    pub tools: Option<Vec<String>>,
}

/// Sandbox launch parameters the loop passes to `SandboxBackend::create`.
#[derive(Debug, Clone)]
pub struct SandboxLaunchConfig {
    pub image: String,
    pub network: SandboxNetwork,
    pub workspace_mount: PathBuf,
    pub memory_limit_mb: Option<i64>,
    pub cpu_quota: Option<i64>,
}

/// Cap for AGENTS.md content in the system prompt (spec §6.3, ~32 KB).
const AGENTS_MD_CAP: usize = 32 * 1024;

impl HarnessConfig {
    /// Load every harness config file under `repo_root/config`.
    pub fn load(repo_root: &Path) -> Result<Self, HarnessError> {
        let config_dir = repo_root.join("config");
        let sandbox_yaml = std::fs::read_to_string(config_dir.join("sandbox.yaml"))
            .map_err(|e| HarnessError::Config(format!("read config/sandbox.yaml: {e}")))?;
        let agents_yaml = std::fs::read_to_string(config_dir.join("agents.yaml"))
            .map_err(|e| HarnessError::Config(format!("read config/agents.yaml: {e}")))?;

        let limits = load_limits(&config_dir.join("harness.yaml"))?;

        let mut sandbox: SandboxConfig = serde_yaml::from_str(&sandbox_yaml)
            .map_err(|e| HarnessError::Config(format!("invalid sandbox.yaml: {e}")))?;
        if let Ok(backend) = std::env::var("THE_LOOP_SANDBOX_BACKEND") {
            if !backend.is_empty() {
                sandbox.backend = backend;
            }
        }
        let agents: AgentsYaml = serde_yaml::from_str(&agents_yaml)
            .map_err(|e| HarnessError::Config(format!("invalid agents.yaml: {e}")))?;
        Ok(Self {
            limits,
            sandbox,
            agents,
        })
    }

    /// Resolve an agent profile: model alias → registry entry, system prompt
    /// assembled once (base prompt + environment + AGENTS.md + skills index).
    pub fn resolve_agent(
        &self,
        repo_root: &Path,
        agent_name: &str,
        registry: &ModelRegistry,
        skills: &SkillsIndex,
    ) -> Result<AgentProfile, HarnessError> {
        let yaml = self
            .agents
            .agents
            .get(agent_name)
            .ok_or_else(|| HarnessError::Config(format!("unknown agent `{agent_name}`")))?;
        let model = yaml.model.as_deref().ok_or_else(|| {
            HarnessError::Config(format!("agent `{agent_name}`: missing `model` alias"))
        })?;
        let system_prompt_file = yaml.system_prompt_file.as_deref().ok_or_else(|| {
            HarnessError::Config(format!(
                "agent `{agent_name}`: missing `system_prompt_file`"
            ))
        })?;
        let entry = registry
            .resolve(model)
            .map_err(|e| HarnessError::Config(format!("agent {agent_name}: {e}")))?;

        let base_prompt = std::fs::read_to_string(repo_root.join(system_prompt_file))
            .map_err(|e| HarnessError::Config(format!("read {system_prompt_file}: {e}")))?;
        let system_prompt = assemble_system_prompt(repo_root, &base_prompt, skills)?;

        // A legacy `tools: [...]` list is an allowlist for the wire schema.
        let tools = match &yaml.tools {
            ToolsEntry::List(list) => Some(list.clone()),
            _ => None,
        };

        Ok(AgentProfile {
            name: agent_name.to_string(),
            model_alias: model.to_string(),
            model_id: entry.id.clone(),
            model_provider: entry.provider.clone(),
            caps: entry.supports.clone(),
            context_window: entry.context_window,
            max_output_tokens: entry.max_output_tokens,
            price: entry.price_per_mtok,
            system_prompt,
            tools,
        })
    }

    pub fn sandbox_launch(&self) -> SandboxLaunchConfig {
        SandboxLaunchConfig {
            image: self.sandbox.docker.image.clone(),
            network: self.sandbox.docker.network(),
            workspace_mount: self.sandbox.local_fs.root.clone(),
            memory_limit_mb: self.sandbox.docker.memory_limit_mb,
            cpu_quota: self.sandbox.docker.cpu_quota,
        }
    }
}

/// Merge YAML limits over defaults (missing keys keep spec §11 values).
fn merge_limits(default: &Limits, loaded: &Limits) -> Limits {
    Limits {
        max_turns: if loaded.max_turns == 0 {
            default.max_turns
        } else {
            loaded.max_turns
        },
        max_total_tokens: if loaded.max_total_tokens == 0 {
            default.max_total_tokens
        } else {
            loaded.max_total_tokens
        },
        max_cost_usd: if loaded.max_cost_usd == 0.0 {
            default.max_cost_usd
        } else {
            loaded.max_cost_usd
        },
        max_duration_secs: if loaded.max_duration_secs == 0 {
            default.max_duration_secs
        } else {
            loaded.max_duration_secs
        },
        max_parallel_tools: if loaded.max_parallel_tools == 0 {
            default.max_parallel_tools
        } else {
            loaded.max_parallel_tools
        },
        turns_per_invocation: if loaded.turns_per_invocation == 0 {
            default.turns_per_invocation
        } else {
            loaded.turns_per_invocation
        },
        max_stop_hook_retries: if loaded.max_stop_hook_retries == 0 {
            default.max_stop_hook_retries
        } else {
            loaded.max_stop_hook_retries
        },
        doom_loop_warn: if loaded.doom_loop_warn == 0 {
            default.doom_loop_warn
        } else {
            loaded.doom_loop_warn
        },
        doom_loop_stop: if loaded.doom_loop_stop == 0 {
            default.doom_loop_stop
        } else {
            loaded.doom_loop_stop
        },
        max_spawn_depth: if loaded.max_spawn_depth == 0 {
            default.max_spawn_depth
        } else {
            loaded.max_spawn_depth
        },
        max_judge_iterations: if loaded.max_judge_iterations == 0 {
            default.max_judge_iterations
        } else {
            loaded.max_judge_iterations
        },
        max_parallel_workers: if loaded.max_parallel_workers == 0 {
            default.max_parallel_workers
        } else {
            loaded.max_parallel_workers
        },
        handoff_hard_tokens: if loaded.handoff_hard_tokens == 0 {
            default.handoff_hard_tokens
        } else {
            loaded.handoff_hard_tokens
        },
        max_concurrent_sessions: if loaded.max_concurrent_sessions == 0 {
            default.max_concurrent_sessions
        } else {
            loaded.max_concurrent_sessions
        },
        approval_timeout_secs: if loaded.approval_timeout_secs == 0 {
            default.approval_timeout_secs
        } else {
            loaded.approval_timeout_secs
        },
    }
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct HarnessFile {
    #[serde(default)]
    limits: Limits,
}

/// `harness.yaml` (`limits:` section) overlaid with
/// `THE_LOOP__HARNESS__LIMITS__*` env vars. YAML is parsed with serde_yaml
/// so numeric underscores (`2_000_000`) stay valid; figment applies the env.
fn load_limits(path: &Path) -> Result<Limits, HarnessError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| HarnessError::Config(format!("read {}: {e}", path.display())))?;
    let file: HarnessFile = serde_yaml::from_str(&raw)
        .map_err(|e| HarnessError::Config(format!("invalid {}: {e}", path.display())))?;
    let file: HarnessFile = Figment::new()
        .merge(Serialized::defaults(file))
        .merge(Env::prefixed("THE_LOOP__HARNESS__").split("__"))
        .extract()
        .map_err(|e| HarnessError::Config(format!("invalid {}: {e}", path.display())))?;
    Ok(merge_limits(&Limits::default(), &file.limits))
}

/// System prompt assembly (once per session — phase-02 plan):
/// base agent prompt + environment block + AGENTS.md (root + nested, capped)
/// + skills index.
fn assemble_system_prompt(
    repo_root: &Path,
    base_prompt: &str,
    skills: &SkillsIndex,
) -> Result<String, HarnessError> {
    let mut out = String::new();
    out.push_str(base_prompt.trim_end());
    out.push_str("\n\n");

    // Environment block (static for the session).
    out.push_str("<environment>\n");
    out.push_str(&format!("os: {}\n", std::env::consts::OS));
    out.push_str("sandbox workdir: /workspace\n");
    let is_git = repo_root.join(".git").exists();
    out.push_str(&format!(
        "host repo: {} (git {})\n",
        repo_root.display(),
        if is_git { "yes" } else { "no" }
    ));
    out.push_str("</environment>\n\n");

    // AGENTS.md: root + nested, capped.
    let agents_md = collect_agents_md(repo_root)?;
    if !agents_md.is_empty() {
        out.push_str("<project instructions>\n");
        let capped: String = agents_md.chars().take(AGENTS_MD_CAP).collect();
        out.push_str(&capped);
        out.push_str("\n</project instructions>\n\n");
    }

    // Skills index: name + description only (~50-100 tokens each, spec §6.3).
    out.push_str("<skills>\n");
    for (name, entry) in skills.entries() {
        out.push_str(&format!("- {name}: {}\n", entry.description));
    }
    out.push_str("</skills>\n");
    out.push_str(
        "Use the load_skill tool to read a skill's full body when it is relevant to the task.\n",
    );
    Ok(out)
}

/// Root AGENTS.md plus nested ones (closest first), deterministic order.
fn collect_agents_md(repo_root: &Path) -> Result<String, HarnessError> {
    let mut found: Vec<PathBuf> = Vec::new();
    let root_file = repo_root.join("AGENTS.md");
    if root_file.is_file() {
        found.push(root_file);
    }
    for entry in walkdir::WalkDir::new(repo_root)
        .max_depth(4)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.file_name() == "AGENTS.md")
    {
        let p = entry.path().to_path_buf();
        if p != repo_root.join("AGENTS.md") && !found.contains(&p) {
            found.push(p);
        }
    }
    found.sort(); // deterministic
    let mut out = String::new();
    for path in found {
        let content = std::fs::read_to_string(&path)
            .map_err(|e| HarnessError::Config(format!("read {}: {e}", path.display())))?;
        if !out.is_empty() {
            out.push_str("\n---\n");
        }
        out.push_str(&format!("// {}\n", path.display()));
        out.push_str(&content);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().expect("config env lock poisoned")
    }

    #[test]
    fn loads_repo_config() {
        let _guard = env_lock();
        // The real repo config must load (startup validation gate).
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let cfg = HarnessConfig::load(&repo_root).unwrap();
        assert_eq!(cfg.limits.max_turns, 50);
        assert_eq!(cfg.limits.max_total_tokens, 2_000_000);
        assert_eq!(cfg.sandbox.backend, "docker");

        let registry = ModelRegistry::from_file(repo_root.join("config/models.yaml")).unwrap();
        let skills = SkillsIndex::load(repo_root.join("config/skills")).unwrap();
        let agent = cfg
            .resolve_agent(&repo_root, "main", &registry, &skills)
            .unwrap();
        assert!(!agent.system_prompt.is_empty());
        assert!(agent.system_prompt.contains("main agent"));
        assert!(agent.system_prompt.contains("<environment>"));
        assert!(agent.system_prompt.contains("<skills>"));
        assert!(!agent.model_id.is_empty());
    }

    #[test]
    fn config_loads_from_env() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.yaml");
        std::fs::write(&path, "limits:\n  max_turns: 12\n").unwrap();
        let loaded = load_limits(&path).unwrap();
        assert_eq!(loaded.max_turns, 12);
        // Missing keys keep the compiled default.
        assert_eq!(
            loaded.max_parallel_workers,
            Limits::default().max_parallel_workers
        );

        // SAFETY: the process env is the figment source under test. Restored
        // before the test returns so later tests see the previous value.
        let previous = std::env::var("THE_LOOP__HARNESS__LIMITS__MAX_TURNS").ok();
        unsafe { std::env::set_var("THE_LOOP__HARNESS__LIMITS__MAX_TURNS", "80") };
        let overridden = load_limits(&path).unwrap();
        match previous {
            Some(value) => unsafe {
                std::env::set_var("THE_LOOP__HARNESS__LIMITS__MAX_TURNS", value)
            },
            None => unsafe { std::env::remove_var("THE_LOOP__HARNESS__LIMITS__MAX_TURNS") },
        }
        assert_eq!(overridden.max_turns, 80);
    }

    #[test]
    fn config_cross_refs_validated() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let registry = ModelRegistry::from_file(repo_root.join("config/models.yaml")).unwrap();
        assert!(registry.resolve("not-a-model").is_err());

        let skills = SkillsIndex::load(repo_root.join("config/skills")).unwrap();
        let registry_tools = crate::tools::ToolRegistry::builtin(std::sync::Arc::new(skills));
        let err = registry_tools
            .validate_agent_tools(&crate::agents::AgentDefinition {
                description: "t".into(),
                model: "fast".into(),
                system_prompt_file: "p.md".into(),
                workspace: the_loop_types::WorkspaceMode::Shared,
                allow: vec!["not_a_tool".into()],
                deny: Vec::new(),
                max_turns: 1,
                report_max_tokens: 10,
            })
            .unwrap_err();
        assert!(err.to_string().contains("not_a_tool"));
    }
}
