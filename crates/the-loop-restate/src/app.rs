//! `AppState`: everything the Session object needs, built ONCE at worker
//! startup (providers, sandbox backend, model registry, per-agent loops,
//! retry policies). Handlers hold `Arc<AppState>`; nothing here touches a
//! handler context, so it is shared across invocations safely.
//!
//! Determinism note: no `Utc::now()`/`Uuid::new_v4()` anywhere in this crate
//! outside journaled `ctx.run` steps / the journaled random seed (spec §8).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restate_sdk::prelude::RunRetryPolicy;
use the_loop_harness::{
    AgentConfig, AgentProfile, ArtifactStore, ContextPipeline, FsArtifactStore, HarnessConfig,
    Limits, McpRegistration, QueryLoop, ToolRegistry, admit_session,
};
use the_loop_llm::{LlmConfig, LlmProvider, ModelRegistry};
use the_loop_sandbox::{SandboxBackend, SandboxConfig, SandboxNetwork, build_sandbox_backend};

/// Restate retry policy for LLM steps (spec §7): max 5 attempts, exponential
/// backoff to 60s. Transient only — terminal LLM errors never retry.
pub fn llm_retry_policy() -> RunRetryPolicy {
    RunRetryPolicy::new()
        .initial_delay(Duration::from_millis(250))
        .exponentiation_factor(2.0)
        .max_delay(Duration::from_secs(60))
        .max_attempts(5)
        .max_duration(Duration::from_secs(300))
}

/// Restate retry policy for local tool steps (spec §7): max 3 attempts for
/// infrastructure failures only — logical failures return as tool results
/// and are never retried by Restate.
pub fn tool_retry_policy() -> RunRetryPolicy {
    RunRetryPolicy::new()
        .initial_delay(Duration::from_millis(100))
        .exponentiation_factor(2.0)
        .max_delay(Duration::from_secs(10))
        .max_attempts(3)
        .max_duration(Duration::from_secs(60))
}

/// Restate retry policy for sandbox create/destroy (spec §8): get-or-create
/// and idempotent destroy tolerate re-execution.
pub fn sandbox_retry_policy() -> RunRetryPolicy {
    RunRetryPolicy::new()
        .initial_delay(Duration::from_millis(200))
        .exponentiation_factor(2.0)
        .max_delay(Duration::from_secs(15))
        .max_attempts(3)
        .max_duration(Duration::from_secs(60))
}

/// Shared worker state (phase-03 plan §AppState).
pub struct AppState {
    pub repo_root: PathBuf,
    /// Provider id → provider (e.g. `commandcode`, `openai_compatible`).
    pub providers: BTreeMap<String, Arc<dyn LlmProvider>>,
    /// Model registry for alias overrides (`config/models.yaml`).
    pub registry: ModelRegistry,
    /// Sandbox backend selected at startup (`config/sandbox.yaml`).
    pub sandbox: Arc<dyn SandboxBackend>,
    /// Artifact store (tool-output spill etc.).
    pub artifacts: Arc<dyn ArtifactStore>,
    /// Global limits (`config/harness.yaml`).
    pub limits: Limits,
    /// Per-agent loops, keyed `"{agent}|{alias_override}|{max_turns_override}"`
    /// (ordered map — deterministic). Built lazily from the repo config.
    pub loops: Mutex<BTreeMap<String, Arc<QueryLoop>>>,
    /// Spawnable agent definitions from `config/agents.yaml`, validated at
    /// startup (phase-04 plan §agents.yaml loader).
    pub agents: Mutex<AgentConfig>,
    /// Named prompts from `config/prompts/*.md` (planner.md, ...) loaded at
    /// startup; the Planner service reads `planner` (phase-05 plan).
    pub prompts: Mutex<BTreeMap<String, String>>,
    /// Subagent loops keyed by agent type — registry filtered by the agent's
    /// allow/deny lists, policy from the definition (phase-04 plan §Worker).
    pub subagent_loops: Mutex<BTreeMap<String, Arc<QueryLoop>>>,
    pub llm_retry: RunRetryPolicy,
    pub tool_retry: RunRetryPolicy,
    pub sandbox_retry: RunRetryPolicy,
    /// Number of distinct submit/resume handler invocations this worker
    /// processed (replay-proof: keyed by invocation id, so retried replays
    /// of the same invocation are counted once).
    pub invocation_counter: std::sync::atomic::AtomicU64,
    /// Distinct invocation ids seen (segment tests).
    pub invocations: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// MCP tools connected by `the-loop serve` before the first loop is built.
    mcp: Mutex<Option<McpRegistration>>,
    /// Session ids currently holding a concurrency slot (phase 8).
    active_sessions: Mutex<std::collections::BTreeSet<String>>,
}

impl AppState {
    /// Build the production app state from the repo config files.
    pub fn load(repo_root: &Path) -> Result<Arc<Self>, String> {
        let sandbox_raw = std::fs::read_to_string(repo_root.join("config/sandbox.yaml"))
            .map_err(|e| format!("config/sandbox.yaml: {e}"))?;
        let sandbox_cfg: SandboxConfig =
            serde_yaml::from_str(&sandbox_raw).map_err(|e| format!("config/sandbox.yaml: {e}"))?;
        Self::load_with_sandbox_cfg(repo_root, &sandbox_cfg)
    }

    /// Same as [`AppState::load`] but with a backend override (CLI
    /// `--sandbox-backend`, e.g. local_fs for machines without Docker).
    pub fn load_with_sandbox_backend(repo_root: &Path, backend: &str) -> Result<Arc<Self>, String> {
        let sandbox_raw = std::fs::read_to_string(repo_root.join("config/sandbox.yaml"))
            .map_err(|e| format!("config/sandbox.yaml: {e}"))?;
        let mut sandbox_cfg: SandboxConfig =
            serde_yaml::from_str(&sandbox_raw).map_err(|e| format!("config/sandbox.yaml: {e}"))?;
        sandbox_cfg.backend = backend.to_string();
        Self::load_with_sandbox_cfg(repo_root, &sandbox_cfg)
    }

    fn load_with_sandbox_cfg(
        repo_root: &Path,
        sandbox_cfg: &SandboxConfig,
    ) -> Result<Arc<Self>, String> {
        let llm_cfg = LlmConfig::from_file(repo_root.join("config/llm.yaml"))
            .map_err(|e| format!("config/llm.yaml: {e}"))?;
        let provider = the_loop_llm::build_provider(&llm_cfg).map_err(|e| e.to_string())?;
        let mut providers = BTreeMap::new();
        providers.insert(provider.id().to_string(), provider);

        let sandbox = build_sandbox_backend(sandbox_cfg).map_err(|e| e.to_string())?;

        let registry = ModelRegistry::from_file(repo_root.join("config/models.yaml"))
            .map_err(|e| e.to_string())?;
        let harness = HarnessConfig::load(repo_root).map_err(|e| e.to_string())?;
        // Spawnable agent definitions, validated against the builtin tool
        // names NOW (fail fast on YAML tool-name typos — phase-04 plan).
        let agents = AgentConfig::from_yaml_entries(&harness.agents).map_err(|e| e.to_string())?;
        {
            let skills = the_loop_harness::SkillsIndex::load(repo_root.join("config/skills"))
                .map_err(|e| e.to_string())?;
            let builtin = ToolRegistry::builtin(std::sync::Arc::new(skills));
            agents.validate(&builtin).map_err(|e| e.to_string())?;
        }
        let artifacts: Arc<dyn ArtifactStore> =
            Arc::new(FsArtifactStore::new(repo_root.join("artifacts")));

        // Named prompts (phase-05 plan §Planner): config/prompts/*.md.
        let mut prompts = BTreeMap::new();
        let prompts_dir = repo_root.join("config").join("prompts");
        if let Ok(entries) = std::fs::read_dir(&prompts_dir) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "md") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(body) = std::fs::read_to_string(&path) {
                            prompts.insert(stem.to_string(), body);
                        }
                    }
                }
            }
        }

        Ok(Arc::new(Self {
            repo_root: repo_root.to_path_buf(),
            providers,
            registry,
            sandbox,
            artifacts,
            limits: harness.limits.clone(),
            loops: Mutex::new(BTreeMap::new()),
            agents: Mutex::new(agents),
            prompts: Mutex::new(prompts),
            subagent_loops: Mutex::new(BTreeMap::new()),
            llm_retry: llm_retry_policy(),
            tool_retry: tool_retry_policy(),
            sandbox_retry: sandbox_retry_policy(),
            invocation_counter: std::sync::atomic::AtomicU64::new(0),
            invocations: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            mcp: Mutex::new(None),
            active_sessions: Mutex::new(std::collections::BTreeSet::new()),
        }))
    }

    /// Test constructor: a prebuilt loop + provider + backend, no repo config.
    pub fn for_tests(
        loop_: QueryLoop,
        provider: Arc<dyn LlmProvider>,
        sandbox: Arc<dyn SandboxBackend>,
        limits: Limits,
        artifacts: Arc<dyn ArtifactStore>,
    ) -> Arc<Self> {
        // Seed the loop under every key the tests resolve: submit uses no
        // alias override; resume uses the header's persisted model alias.
        let mut loops = BTreeMap::new();
        let base_key = loop_key(loop_.agent.name.as_str(), None, limits.max_turns);
        let alias_key = loop_key(
            loop_.agent.name.as_str(),
            Some(loop_.agent.model_alias.as_str()),
            limits.max_turns,
        );
        let arc = Arc::new(loop_);
        loops.insert(base_key.clone(), arc.clone());
        if alias_key != base_key {
            loops.insert(alias_key, arc);
        }
        let mut providers = BTreeMap::new();
        providers.insert(provider.id().to_string(), provider);
        Arc::new(Self {
            repo_root: PathBuf::from("."),
            providers,
            registry: ModelRegistry::default(),
            sandbox,
            artifacts,
            limits,
            loops: Mutex::new(loops),
            agents: Mutex::new(AgentConfig::default()),
            prompts: Mutex::new(BTreeMap::new()),
            subagent_loops: Mutex::new(BTreeMap::new()),
            llm_retry: llm_retry_policy(),
            tool_retry: tool_retry_policy(),
            sandbox_retry: sandbox_retry_policy(),
            invocation_counter: std::sync::atomic::AtomicU64::new(0),
            invocations: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            mcp: Mutex::new(None),
            active_sessions: Mutex::new(std::collections::BTreeSet::new()),
        })
    }

    /// Take a concurrency slot for `session_id`. Idempotent for the same id.
    pub fn try_admit(&self, session_id: &str) -> bool {
        let mut active = self
            .active_sessions
            .lock()
            .expect("active sessions lock poisoned");
        admit_session(&mut active, session_id, self.limits.max_concurrent_sessions)
    }

    pub fn release_session(&self, session_id: &str) {
        self.active_sessions
            .lock()
            .expect("active sessions lock poisoned")
            .remove(session_id);
    }

    /// Store tools from [`McpManager::connect_all`] before serving.
    pub fn set_mcp(&self, registration: McpRegistration) {
        *self.mcp.lock().expect("mcp lock poisoned") = Some(registration);
    }

    /// Test hook: replace the spawnable agent definitions (phase-04 tests
    /// seed custom agents without touching `config/agents.yaml`).
    pub fn test_set_agents(&self, agents: AgentConfig) {
        *self.agents.lock().expect("agents lock poisoned") = agents;
    }

    /// Test hook: seed a subagent loop keyed by agent type.
    pub fn seed_subagent(&self, agent_type: impl Into<String>, loop_: QueryLoop) {
        self.subagent_loops
            .lock()
            .expect("subagent loops lock poisoned")
            .insert(agent_type.into(), Arc::new(loop_));
    }

    /// Test hook: seed a named prompt (planner marker assertions).
    pub fn test_seed_prompt(&self, name: &str, body: &str) {
        self.prompts
            .lock()
            .expect("prompts lock poisoned")
            .insert(name.to_string(), body.to_string());
    }

    /// A named prompt from `config/prompts/{name}.md` (phase-05 plan §Planner).
    pub fn prompt(&self, name: &str) -> Result<String, String> {
        self.prompts
            .lock()
            .expect("prompts lock poisoned")
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no prompt `{name}` (config/prompts/{name}.md)"))
    }

    /// Record a handler invocation (replay-proof: distinct invocation ids).
    pub fn record_invocation(&self, invocation_id: &str) {
        self.invocation_counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.invocations
            .lock()
            .expect("invocations lock poisoned")
            .insert(invocation_id.to_string());
    }

    /// The provider for a model's provider id (404-equivalent → error).
    pub fn llm_for(&self, provider_id: &str) -> Result<Arc<dyn LlmProvider>, String> {
        self.providers
            .get(provider_id)
            .cloned()
            .ok_or_else(|| format!("no provider `{provider_id}` configured"))
    }

    /// Build (or fetch the cached) loop for `agent`, honoring a model-alias
    /// override and a per-run turn cap (phase-03 `RunOverrides`).
    pub async fn loop_for(
        &self,
        agent: &str,
        alias_override: Option<&str>,
        max_turns_override: Option<u32>,
    ) -> Result<Arc<QueryLoop>, String> {
        let max_turns = max_turns_override.unwrap_or(self.limits.max_turns);
        let key = loop_key(agent, alias_override, max_turns);
        if let Some(l) = self.loops.lock().expect("loops lock poisoned").get(&key) {
            return Ok(l.clone());
        }

        let mut loop_ = QueryLoop::from_config(&self.repo_root, agent, self.artifacts.clone())
            .map_err(|e| e.to_string())?;
        if let Some(alias) = alias_override {
            let entry = self.registry.resolve(alias).map_err(|e| e.to_string())?;
            let profile = AgentProfile {
                model_alias: alias.to_string(),
                model_id: entry.id.clone(),
                model_provider: entry.provider.clone(),
                caps: entry.supports.clone(),
                context_window: entry.context_window,
                max_output_tokens: entry.max_output_tokens,
                price: entry.price_per_mtok,
                ..loop_.agent.clone()
            };
            let context = ContextPipeline::new(
                &profile.caps,
                profile.context_window,
                profile.max_output_tokens,
                loop_.limits.clone(),
                self.artifacts.clone(),
            );
            loop_.agent = profile;
            loop_.context = context;
        }
        if max_turns != self.limits.max_turns {
            loop_.limits.max_turns = max_turns;
        }
        if let Some(reg) = self.mcp.lock().expect("mcp lock poisoned").clone() {
            loop_.attach_mcp(&reg);
        }
        let arc = Arc::new(loop_);
        self.loops
            .lock()
            .expect("loops lock poisoned")
            .insert(key, arc.clone());
        Ok(arc)
    }

    /// Build (or fetch the cached) subagent loop for `agent_type`
    /// (phase-04 plan §Worker): registry filtered by the agent's allow/deny
    /// lists, policy from the definition, `max_turns` from the YAML. The
    /// per-invocation policy intersection and budget caps are applied in the
    /// Worker handler on top of this base.
    pub async fn subagent_loop(&self, agent_type: &str) -> Result<Arc<QueryLoop>, String> {
        if let Some(l) = self
            .subagent_loops
            .lock()
            .expect("subagent loops lock poisoned")
            .get(agent_type)
        {
            return Ok(l.clone());
        }
        let mut loop_ = QueryLoop::from_config_for_subagent(
            &self.repo_root,
            agent_type,
            self.artifacts.clone(),
        )
        .map_err(|e| e.to_string())?;
        if let Some(reg) = self.mcp.lock().expect("mcp lock poisoned").clone() {
            loop_.attach_mcp(&reg);
        }
        let arc = Arc::new(loop_);
        self.subagent_loops
            .lock()
            .expect("subagent loops lock poisoned")
            .insert(agent_type.to_string(), arc.clone());
        Ok(arc)
    }
}

fn loop_key(agent: &str, alias: Option<&str>, max_turns: u32) -> String {
    format!("{agent}|{}|{max_turns}", alias.unwrap_or("-"))
}

/// Build a test loop directly (no repo config) — mirrors the harness test
/// fixtures. `sandbox_network` lets tests avoid Docker.
#[allow(clippy::too_many_arguments)]
pub fn test_loop(
    registry: std::sync::Arc<the_loop_harness::ToolRegistry>,
    permissions: std::sync::Arc<the_loop_harness::PermissionPolicy>,
    hooks: std::sync::Arc<the_loop_harness::HookRegistry>,
    context: ContextPipeline,
    agent: AgentProfile,
    limits: Limits,
    workspace_mount: PathBuf,
    network: SandboxNetwork,
) -> QueryLoop {
    QueryLoop::new(
        registry,
        permissions,
        hooks,
        context,
        agent,
        limits,
        the_loop_harness::SandboxLaunchConfig {
            image: String::new(),
            network,
            workspace_mount,
            memory_limit_mb: None,
            cpu_quota: None,
        },
    )
}
