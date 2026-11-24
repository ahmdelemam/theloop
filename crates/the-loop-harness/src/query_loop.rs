//! `QueryLoop::drive` — the ONE agent loop (spec §3). Phase 3's
//! `RestateRuntime` plugs into this same generic function; there is never a
//! second loop implementation.

use std::sync::Arc;

use the_loop_sandbox::{SandboxCreateOptions, SandboxNetwork};
use the_loop_types::{
    AgentEvent, ContentBlock, Message, ModelResponse, StopReason, TaskStatus, Usage,
};

use crate::agents::AgentConfig;
use crate::artifacts::ArtifactStore;
use crate::config::{AgentProfile, HarnessConfig, SandboxLaunchConfig};
use crate::context::ContextPipeline;
use crate::error::HarnessError;
use crate::hooks::{HookRegistry, StopDecision};
use crate::limits::{Limits, StopTrigger};
use crate::permissions::{PermissionMode, PermissionPolicy};
use crate::runtime::AgentRuntime;
use crate::state::{DoomVerdict, LoopState};
use crate::tools::registry::ToolRegistry;
use crate::tools::spec::{ToolResult, ToolUse};

/// Final answer of a `Done` run.
#[derive(Debug, Clone)]
pub struct FinalAnswer {
    pub text: String,
    pub turns: u32,
    pub usage: Usage,
}

/// Budget-stop wrap-up result (spec §4: usable, not failed).
#[derive(Debug, Clone)]
pub struct WrapUp {
    pub summary: String,
    pub trigger: StopTrigger,
}

/// How a drive ended (phase-02 plan).
#[derive(Debug, Clone)]
pub enum RunOutcome {
    Done(FinalAnswer),
    Incomplete(WrapUp),
    Failed(String),
    Cancelled,
    Yielded,
}

/// The harness loop: tools + permissions + hooks + context (phase-02 plan).
#[derive(Clone)]
pub struct QueryLoop {
    pub registry: Arc<ToolRegistry>,
    pub permissions: Arc<PermissionPolicy>,
    pub hooks: Arc<HookRegistry>,
    pub context: ContextPipeline,
    pub agent: AgentProfile,
    pub limits: Limits,
    pub sandbox: SandboxLaunchConfig,
    /// Spawnable agent definitions (phase-04); empty when spawning is off.
    pub agents: Arc<AgentConfig>,
}

impl QueryLoop {
    /// Build a loop from the repo config (`config/`), resolving the named
    /// agent through the model registry (spec §12).
    pub fn from_config(
        repo_root: &std::path::Path,
        agent_name: &str,
        artifacts: Arc<dyn ArtifactStore>,
    ) -> Result<Self, HarnessError> {
        let cfg = HarnessConfig::load(repo_root)?;
        let registry = the_loop_llm::ModelRegistry::from_file(repo_root.join("config/models.yaml"))
            .map_err(|e| HarnessError::Config(e.to_string()))?;
        let skills = crate::tools::skills::SkillsIndex::load(repo_root.join("config/skills"))?;
        let agent = cfg.resolve_agent(repo_root, agent_name, &registry, &skills)?;
        let agents = Arc::new(AgentConfig::from_yaml_entries(&cfg.agents)?);
        let mut tool_registry = ToolRegistry::builtin(Arc::new(skills));
        // The main loop may spawn subagents (phase-04); the tool enum comes
        // from the loaded agents.yaml. Budget slicing uses this loop's limits.
        tool_registry.enable_spawning(agents.clone(), cfg.limits.clone(), agent.price);
        let memory = the_loop_memory::open_config(repo_root)
            .map_err(|e| HarnessError::Config(e.to_string()))?;
        tool_registry.enable_memory(memory);
        // Startup validation: a tool-name typo in agents.yaml fails here.
        agents.validate(&tool_registry)?;
        let permissions = Arc::new(PermissionPolicy::new(PermissionMode::Default));
        let context = ContextPipeline::new(
            &agent.caps,
            agent.context_window,
            agent.max_output_tokens,
            cfg.limits.clone(),
            artifacts,
        );
        let limits = cfg.limits.clone();
        let sandbox = cfg.sandbox_launch();
        Ok(Self {
            registry: Arc::new(tool_registry),
            permissions,
            hooks: Arc::new(HookRegistry::new()),
            context,
            agent,
            limits,
            sandbox,
            agents,
        })
    }

    /// Build a SUBAGENT loop (phase-04 plan §Worker): same profile resolution
    /// as the parent, but the registry is filtered by the agent's allow/deny
    /// lists (deny wins), the policy is the agent's own (parent intersection
    /// happens per-invocation in the Worker), and `max_turns` comes from the
    /// definition. NO spawn tool — children never spawn in v1.
    pub fn from_config_for_subagent(
        repo_root: &std::path::Path,
        agent_type: &str,
        artifacts: Arc<dyn ArtifactStore>,
    ) -> Result<Self, HarnessError> {
        let cfg = HarnessConfig::load(repo_root)?;
        let registry = the_loop_llm::ModelRegistry::from_file(repo_root.join("config/models.yaml"))
            .map_err(|e| HarnessError::Config(e.to_string()))?;
        let skills = crate::tools::skills::SkillsIndex::load(repo_root.join("config/skills"))?;
        let agents = AgentConfig::from_yaml_entries(&cfg.agents)?;
        let def = agents
            .definition(agent_type)
            .ok_or_else(|| HarnessError::Config(format!("unknown subagent type `{agent_type}`")))?;
        let agent = cfg.resolve_agent(repo_root, agent_type, &registry, &skills)?;
        let builtin = ToolRegistry::builtin(Arc::new(skills));
        builtin.validate_agent_tools(def)?;
        let tool_registry = builtin.child_registry();
        let permissions = Arc::new(def.policy_denying_others(&tool_registry));
        let context = ContextPipeline::new(
            &agent.caps,
            agent.context_window,
            agent.max_output_tokens,
            cfg.limits.clone(),
            artifacts,
        );
        let mut limits = cfg.limits.clone();
        limits.max_turns = def.max_turns;
        let sandbox = cfg.sandbox_launch();
        Ok(Self {
            registry: Arc::new(tool_registry),
            permissions,
            hooks: Arc::new(HookRegistry::new()),
            context,
            // The wire allowlist mirrors the definition's allow list.
            agent: AgentProfile {
                tools: Some(def.allow.clone()),
                ..agent
            },
            limits,
            sandbox,
            agents: Arc::new(agents),
        })
    }

    /// Merge MCP tools discovered at startup. No-op when the registry is
    /// already shared (loops are attached before they are cached).
    pub fn attach_mcp(&mut self, reg: &crate::mcp::McpRegistration) {
        let Some(registry) = Arc::get_mut(&mut self.registry) else {
            return;
        };
        if registry.register_mcp(reg.tools.clone(), reg.defer_threshold)
            && !reg.prompt_note.is_empty()
        {
            self.agent.system_prompt.push_str("\n\n");
            self.agent.system_prompt.push_str(&reg.prompt_note);
        }
    }

    /// Construct a loop directly (tests). Spawning is OFF unless the caller
    /// registered the spawn tool via [`ToolRegistry::enable_spawning`]; use
    /// [`QueryLoop::with_agents`] to attach the definitions.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: Arc<ToolRegistry>,
        permissions: Arc<PermissionPolicy>,
        hooks: Arc<HookRegistry>,
        context: ContextPipeline,
        agent: AgentProfile,
        limits: Limits,
        sandbox: SandboxLaunchConfig,
    ) -> Self {
        Self {
            registry,
            permissions,
            hooks,
            context,
            agent,
            limits,
            sandbox,
            agents: Arc::new(AgentConfig::default()),
        }
    }

    /// Attach spawnable agent definitions (phase-04; used by tests and the
    /// Restate app state).
    pub fn with_agents(mut self, agents: Arc<AgentConfig>) -> Self {
        self.agents = agents;
        self
    }

    /// Per-invocation runtime config (phase-04 Worker): swap the policy
    /// (parent ∩ agent) and the budget-capped limits without rebuilding the
    /// loop.
    pub fn with_runtime_config(&self, permissions: Arc<PermissionPolicy>, limits: Limits) -> Self {
        let mut out = self.clone();
        out.permissions = permissions;
        out.limits = limits;
        out
    }

    /// Cap this loop's limits with a task budget (`--budget`). Per-session and
    /// NOT part of the loop cache key, so two sessions of the same agent can
    /// carry different budgets without rebuilding the cached loop.
    pub fn with_budget(&self, budget: &the_loop_types::TaskBudget) -> Self {
        let mut limits = self.limits.clone();
        limits.cap_with(budget);
        self.with_runtime_config(self.permissions.clone(), limits)
    }

    /// Session start: create the sandbox (get-or-create, spec §8), freeze the
    /// system prompt into state, run `session_start` hooks.
    pub async fn start_session<R: AgentRuntime>(
        &self,
        rt: &R,
        st: &mut LoopState,
    ) -> Result<(), HarnessError> {
        let opts = SandboxCreateOptions {
            session_id: st.session_id.clone(),
            agent_id: Some(st.agent_id.clone()),
            image: self.sandbox.image.clone(),
            workspace_mount: self.sandbox.workspace_mount.clone(),
            env: std::collections::BTreeMap::new(),
            network: self.sandbox.network,
            memory_limit_mb: self.sandbox.memory_limit_mb,
            cpu_quota: self.sandbox.cpu_quota,
        };
        let handle = rt.sandbox_backend().create(opts).await?;
        rt.attach_sandbox(handle);
        st.system_prompt = self.agent.system_prompt.clone();
        st.started_at = rt.now();
        st.status = TaskStatus::Running;
        self.hooks.on_session_start(st).await?;
        Ok(())
    }

    /// Submit a user message (runs `user_prompt_submit` hooks).
    pub async fn submit_user<R: AgentRuntime>(
        &self,
        rt: &R,
        st: &mut LoopState,
        mut msg: Message,
    ) -> Result<(), HarnessError> {
        self.hooks.on_user_prompt_submit(&mut msg).await?;
        let _ = rt;
        st.push(msg);
        Ok(())
    }

    /// The turn algorithm (spec §3 reference pseudocode).
    pub async fn drive<R: AgentRuntime>(
        &self,
        rt: &R,
        st: &mut LoopState,
    ) -> Result<RunOutcome, HarnessError> {
        loop {
            rt.drain_inbox(st).await?;

            // Budget / doom-loop ceilings → tool-less wrap-up (spec §4).
            if let Some(trigger) = self.limits.check(st, rt.now(), &self.agent.price) {
                return self.wrap_up(rt, st, trigger).await;
            }

            rt.emit(AgentEvent::TurnStarted { turn: st.turn });
            self.context
                .maybe_shrink(rt, st, &self.hooks, &self.agent)
                .await?;
            let req = self.context.prepare(st, &self.registry, &self.agent)?;
            let resp = rt.llm(&format!("llm.turn.{}", st.turn), req).await?;
            st.usage.add(&resp.usage);
            st.last_input_tokens = resp.usage.total_input();
            st.last_call_len = st.messages.len();
            let text_preview = preview_chars(&resp.message.visible_text(), 200);
            let thinking = thinking_preview(&resp.message);
            st.push(resp.message.clone());
            rt.emit(AgentEvent::AssistantMessage {
                turn: st.turn,
                text_preview,
                thinking,
            });
            rt.emit(AgentEvent::Usage {
                turn: st.turn,
                usage: resp.usage,
                cost_usd: self.agent.price.cost_usd(
                    resp.usage.input_tokens,
                    resp.usage.cached_input_tokens,
                    resp.usage.output_tokens,
                ),
            });

            match resp.stop_reason {
                StopReason::ToolUse => {
                    st.max_tokens_retry = 0;
                    let uses: Vec<ToolUse> = resp
                        .message
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::ToolUse { .. } => Some(ToolUse::from(b)),
                            _ => None,
                        })
                        .collect();
                    let results = self
                        .registry
                        .execute_batch(
                            rt,
                            st,
                            &uses,
                            &self.permissions,
                            &self.hooks,
                            self.limits.max_parallel_tools,
                        )
                        .await?;
                    st.push(Message::tool_results(
                        results.into_iter().map(|r| r.to_block()).collect(),
                    ));
                    if !uses.is_empty() {
                        match st.doom.observe(&uses, &self.limits) {
                            DoomVerdict::Warn => st.push(Message::user(
                                "You have repeated the same tool calls 3 times in a row. \
                                 Change your approach.",
                            )),
                            DoomVerdict::Stop => {} // limits.check wraps up next iteration
                            DoomVerdict::None => {}
                        }
                    }
                }
                StopReason::EndTurn => {
                    st.max_tokens_retry = 0;
                    match self.hooks.on_stop(st).await? {
                        StopDecision::Allow => {
                            return Ok(self.finish_done(rt, st));
                        }
                        StopDecision::Continue(msg)
                            if st.stop_hook_retries < self.limits.max_stop_hook_retries =>
                        {
                            st.stop_hook_retries += 1;
                            st.push(Message::user(msg));
                        }
                        // Cap reached — accept the finish (spec §3).
                        StopDecision::Continue(_) => {
                            return Ok(self.finish_done(rt, st));
                        }
                    }
                }
                StopReason::MaxTokens => {
                    self.handle_truncation(st, &resp);
                }
                StopReason::Refusal | StopReason::ContentFilter => {
                    st.status = TaskStatus::Failed;
                    rt.emit(AgentEvent::Finished {
                        status: TaskStatus::Failed,
                    });
                    return Ok(RunOutcome::Failed(format!(
                        "model stopped: {:?}",
                        resp.stop_reason
                    )));
                }
                StopReason::Other(reason) => {
                    return Err(HarnessError::UnexpectedStop(reason));
                }
            }

            st.turn += 1;
            rt.checkpoint(st).await?;
            if rt.should_yield(st) {
                return Ok(RunOutcome::Yielded);
            }
        }
    }

    fn finish_done<R: AgentRuntime>(&self, rt: &R, st: &mut LoopState) -> RunOutcome {
        st.status = TaskStatus::Done;
        let text = st
            .messages
            .iter()
            .rev()
            .find(|m| m.role == the_loop_types::Role::Assistant)
            .map(|m| m.visible_text())
            .unwrap_or_default();
        rt.emit(AgentEvent::Finished {
            status: TaskStatus::Done,
        });
        RunOutcome::Done(FinalAnswer {
            text,
            turns: st.turn + 1,
            usage: st.usage,
        })
    }

    /// MaxTokens handling (spec §4): text truncation → "continue exactly
    /// where you stopped"; mid-tool-call truncation → error result for the
    /// partial call, one retry with doubled `max_output_tokens`.
    fn handle_truncation(&self, st: &mut LoopState, resp: &ModelResponse) {
        let has_tools = resp
            .message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        st.push(resp.message.clone());
        if has_tools {
            let uses: Vec<ToolUse> = resp
                .message
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { .. } => Some(ToolUse::from(b)),
                    _ => None,
                })
                .collect();
            let results: Vec<ToolResult> = uses
                .iter()
                .map(|u| {
                    ToolResult::error(&u.id, "tool call was truncated by max_tokens; retry it")
                })
                .collect();
            st.push(Message::tool_results(
                results.into_iter().map(|r| r.to_block()).collect(),
            ));
            if st.max_tokens_retry == 0 {
                st.max_tokens_retry = 1;
                st.push(Message::user(
                    "Your output was truncated before your tool call completed. Retry the tool call.",
                ));
            } else {
                st.max_tokens_retry = 0;
                st.push(Message::user(
                    "Output was truncated again. Proceed without this tool call.",
                ));
            }
        } else {
            st.push(Message::user("continue exactly where you stopped"));
        }
    }

    /// One extra tool-less call asking for a status summary (spec §4).
    async fn wrap_up<R: AgentRuntime>(
        &self,
        rt: &R,
        st: &mut LoopState,
        trigger: StopTrigger,
    ) -> Result<RunOutcome, HarnessError> {
        st.status = TaskStatus::Incomplete;
        let prompt = format!(
            "The run stopped: {}. Provide a concise status summary: \
             what is done, what remains, and the next steps.",
            trigger.describe()
        );
        let req = self.context.prepare_wrapup(st, &self.agent, prompt)?;
        let summary = match rt.llm("llm.wrapup", req).await {
            Ok(resp) => {
                let text = resp.message.visible_text();
                if text.is_empty() {
                    "(no summary)".to_string()
                } else {
                    text
                }
            }
            Err(e) => format!("(wrap-up call failed: {e})"),
        };
        rt.emit(AgentEvent::Finished {
            status: TaskStatus::Incomplete,
        });
        Ok(RunOutcome::Incomplete(WrapUp { summary, trigger }))
    }
}

const THINKING_EVENT_CAP: usize = 4_000;

fn preview_chars(text: &str, cap: usize) -> String {
    text.chars().take(cap).collect()
}

fn thinking_preview(message: &Message) -> Option<String> {
    let text = message.thinking_text();
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        let mut clipped = preview_chars(text, THINKING_EVENT_CAP);
        if text.chars().nth(THINKING_EVENT_CAP).is_some() {
            clipped.push('…');
        }
        Some(clipped)
    }
}

/// Convenience for tests: minimal sandbox launch config (local_fs).
pub fn local_fs_launch(workspace_mount: std::path::PathBuf) -> SandboxLaunchConfig {
    SandboxLaunchConfig {
        image: String::new(),
        network: SandboxNetwork::Isolated,
        workspace_mount,
        memory_limit_mb: None,
        cpu_quota: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_loop_types::ContentBlock;

    #[test]
    fn thinking_preview_keeps_readable_text_and_drops_empty() {
        let with_thinking = Message::assistant(vec![
            ContentBlock::Reasoning {
                provider: "commandcode".into(),
                summary: Some("  look at the tests  ".into()),
                opaque: serde_json::json!({"signature": "sig"}),
            },
            ContentBlock::text("done"),
        ]);
        assert_eq!(
            thinking_preview(&with_thinking).as_deref(),
            Some("look at the tests")
        );
        assert_eq!(preview_chars(&with_thinking.visible_text(), 200), "done");

        let answer_only = Message::assistant(vec![ContentBlock::text("done")]);
        assert_eq!(thinking_preview(&answer_only), None);
    }
}
