//! `ToolRegistry` + batch execution (spec §5.3): consecutive read-only calls
//! run in parallel (capped), writes run alone in order; results come back in
//! original call order, exactly one per call — including deny/timeout errors.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::join_all;
use the_loop_llm::{PricePerMtok, ToolSpecWire};
use the_loop_types::{AgentEvent, Budget, ContentBlock, Role, SubagentHandoff, SubagentStatus};

use crate::agents::{AgentConfig, SpawnToolConfig};
use crate::error::HarnessError;
use crate::hooks::HookRegistry;
use crate::limits::Limits;
use crate::permissions::{Decision, PermissionPolicy};
use crate::runtime::{AgentRuntime, ApprovalDecision, ApprovalRequest};
use crate::state::LoopState;
use crate::tools::output::spill_result;
use crate::tools::skills::SkillsIndex;
use crate::tools::spawn_subagent::SpawnSubagentTool;
use crate::tools::spec::{Tool, ToolContext, ToolKind, ToolResult, ToolUse};
use the_loop_types::RiskLevel;

/// All builtin tools, keyed by name (BTreeMap → deterministic wire order).
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    skills: Arc<SkillsIndex>,
    /// Spawning config (agents + parent limits/price) — set by
    /// [`ToolRegistry::enable_spawning`]; the durable dispatch path needs it.
    spawn: Option<SpawnToolConfig>,
    /// Cross-session memory (phase 11). Absent until [`ToolRegistry::enable_memory`].
    memory: Option<std::sync::Arc<crate::tools::memory::MemoryHandle>>,
    /// MCP tools hidden behind `search_tools` (phase 7). Shared with child
    /// registries so an activation lasts for the session.
    deferred: Option<Arc<crate::mcp::DeferredTools>>,
}

impl ToolRegistry {
    pub fn new(skills: Arc<SkillsIndex>) -> Self {
        Self {
            tools: BTreeMap::new(),
            skills,
            spawn: None,
            deferred: None,
            memory: None,
        }
    }

    /// The builtin tools (phase-02 plan tool table + phase-05 additions).
    pub fn builtin(skills: Arc<SkillsIndex>) -> Self {
        let mut registry = Self::new(skills);
        registry.register(Arc::new(crate::tools::read_file::ReadFileTool::new()));
        registry.register(Arc::new(crate::tools::edit_file::EditFileTool::new()));
        registry.register(Arc::new(crate::tools::write_file::WriteFileTool::new()));
        registry.register(Arc::new(crate::tools::glob_search::GlobSearchTool::new()));
        registry.register(Arc::new(crate::tools::grep::GrepTool::new()));
        registry.register(Arc::new(crate::tools::git_diff::GitDiffTool::new()));
        registry.register(Arc::new(crate::tools::shell::ShellTool::new()));
        registry.register(Arc::new(crate::tools::todos::WriteTodosTool::new()));
        registry.register(Arc::new(
            crate::tools::request_approval::RequestApprovalTool::new(),
        ));
        registry.register(Arc::new(crate::tools::skills::LoadSkillTool::new()));
        registry.register(Arc::new(
            crate::tools::escalate_to_plan::EscalateToPlanTool::new(),
        ));
        registry
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name.clone(), tool);
    }

    /// Register MCP tools. Above `defer_threshold`, only `search_tools` is
    /// visible until a query activates matches. Returns whether loading was
    /// deferred.
    pub fn register_mcp(&mut self, tools: Vec<Arc<dyn Tool>>, defer_threshold: usize) -> bool {
        if tools.len() > defer_threshold {
            let deferred = Arc::new(crate::mcp::DeferredTools::new(tools));
            self.register(Arc::new(crate::mcp::SearchTools::new(deferred.clone())));
            self.deferred = Some(deferred);
            true
        } else {
            for tool in tools {
                self.register(tool);
            }
            false
        }
    }

    /// Enable `spawn_subagent` (phase-04 plan): registers the tool with an
    /// `agent_type` enum from the loaded agents.yaml and stores the spawn
    /// config the durable dispatch path needs (budget slicing, depth gate).
    pub fn enable_spawning(
        &mut self,
        agents: Arc<AgentConfig>,
        limits: Limits,
        price: PricePerMtok,
    ) {
        let types = agents.spawnable_types();
        self.spawn = Some(SpawnToolConfig {
            agents,
            limits,
            price,
        });
        self.register(Arc::new(SpawnSubagentTool::new(&types)));
    }

    /// Register `remember`, `recall`, and `search_memory` on this registry.
    pub fn enable_memory(&mut self, opened: the_loop_memory::OpenedMemory) {
        let handle = std::sync::Arc::new(crate::tools::memory::MemoryHandle {
            store: opened.store,
            tenant_id: opened.tenant_id,
            user_id: opened.user_id,
        });
        self.memory = Some(handle.clone());
        self.register(Arc::new(crate::tools::memory::RememberTool::new(
            handle.clone(),
        )));
        self.register(Arc::new(crate::tools::memory::RecallTool::new(
            handle.clone(),
            false,
        )));
        self.register(Arc::new(crate::tools::memory::RecallTool::new(
            handle, true,
        )));
    }

    /// Registered tool names (deterministic order) — used to validate
    /// `config/agents.yaml` allow/deny lists at startup.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        if let Some(deferred) = &self.deferred {
            for tool in deferred.active_tools() {
                let name = tool.spec().name.clone();
                if !names.iter().any(|n| n == &name) {
                    names.push(name);
                }
            }
        }
        names.sort();
        names
    }

    /// The child's registry (phase-04 plan §Worker): identical tools MINUS
    /// the spawn tool — children never spawn in v1. Unallowed tools are NOT
    /// dropped here: the wire allowlist hides them from the model and
    /// [`crate::agents::AgentDefinition::policy_denying_others`] denies them
    /// at runtime, so the denial is visible as a policy decision.
    pub fn child_registry(&self) -> Self {
        let mut out = Self {
            tools: BTreeMap::new(),
            skills: self.skills.clone(),
            spawn: None,
            deferred: self.deferred.clone(),
            memory: self.memory.clone(),
        };
        for (name, tool) in &self.tools {
            if name == "spawn_subagent" {
                continue;
            }
            out.tools.insert(name.clone(), tool.clone());
        }
        out
    }

    /// Validate one agent definition's tool names against this registry
    /// (fail fast on YAML typos — phase-04 plan §risks).
    pub fn validate_agent_tools(
        &self,
        def: &crate::agents::AgentDefinition,
    ) -> Result<(), HarnessError> {
        let mut known = self.names();
        known.push("spawn_subagent".to_string());
        known.push("escalate_to_plan".to_string());
        for tool in def.allow.iter().chain(def.deny.iter()) {
            // Globs and MCP names are resolved when servers connect. An
            // optional server may contribute no tools at validation time.
            if tool.contains('*') || tool.starts_with("mcp__") {
                continue;
            }
            if !known.iter().any(|k| k == tool) {
                return Err(HarnessError::Config(format!(
                    "unknown tool `{tool}` (known: {})",
                    known.join(", ")
                )));
            }
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        if let Some(tool) = self.tools.get(name) {
            return Some(tool);
        }
        self.deferred.as_ref().and_then(|d| d.get(name))
    }

    pub fn skills(&self) -> &Arc<SkillsIndex> {
        &self.skills
    }

    /// Wire specs, sorted by name (spec §6.1), filtered by the agent's tool
    /// allowlist when one is set.
    pub fn wire_tools(&self, allowlist: Option<&[String]>) -> Vec<ToolSpecWire> {
        let mut entries: Vec<(String, Arc<dyn Tool>)> = self
            .tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.clone()))
            .collect();
        if let Some(deferred) = &self.deferred {
            for tool in deferred.active_tools() {
                let name = tool.spec().name.clone();
                if !entries.iter().any(|(n, _)| n == &name) {
                    entries.push((name, tool));
                }
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
            .into_iter()
            .filter(|(name, _)| {
                allowlist
                    .map(|allowed| {
                        allowed
                            .iter()
                            .any(|pattern| crate::mcp::tool_name_matches(pattern, name))
                    })
                    .unwrap_or(true)
            })
            .map(|(name, tool)| ToolSpecWire {
                name,
                description: tool.spec().description.clone(),
                parameters: tool.spec().input_schema.clone(),
            })
            .collect()
    }

    /// Execute all tool calls of one assistant turn (spec §5.2/§5.3).
    /// Every call gets exactly one result, in original order.
    pub async fn execute_batch<R: AgentRuntime>(
        &self,
        rt: &R,
        st: &mut LoopState,
        calls: &[ToolUse],
        permissions: &PermissionPolicy,
        hooks: &HookRegistry,
        max_parallel: usize,
    ) -> Result<Vec<ToolResult>, HarnessError> {
        let ctx = rt.tool_context(st, &self.skills)?;
        // Sync todos into the shared cell; write back after the batch.
        ctx.todos.set(st.todos.clone());
        let ctx_ref = &ctx;

        // Group consecutive read-only Local calls into parallel batches;
        // everything else runs alone, in order (spec §5.3).
        let mut groups: Vec<Vec<&ToolUse>> = Vec::new();
        for call in calls {
            let read_only = self
                .get(&call.name)
                .map(|t| t.spec().annotations.read_only)
                .unwrap_or(false);
            if read_only {
                match groups.last_mut() {
                    Some(last) if last.len() < usize::MAX => last.push(call),
                    _ => groups.push(vec![call]),
                }
            } else {
                groups.push(vec![call]);
            }
        }

        let mut results: Vec<Option<ToolResult>> = Vec::new();
        for group in groups {
            let parallel = group.len() > 1;
            let group_results: Vec<ToolResult> = if parallel {
                // Cap concurrency at max_parallel_tools. Read-only Local calls
                // only — durable tools are never read-only, so they never
                // enter a parallel group.
                let mut chunked = Vec::new();
                for chunk in group.chunks(max_parallel.max(1)) {
                    let futures: Vec<_> = chunk
                        .iter()
                        .map(|call| {
                            let step = format!("tool.{}.{}.{}", st.turn, call.name, call.id);
                            async move {
                                self.run_one(rt, ctx_ref, permissions, hooks, call, &step, None)
                                    .await
                            }
                        })
                        .collect();
                    for item in join_all(futures).await {
                        chunked.push(item?);
                    }
                }
                chunked
            } else {
                let call = group[0];
                let step = format!("tool.{}.{}.{}", st.turn, call.name, call.id);
                vec![
                    self.run_one(rt, ctx_ref, permissions, hooks, call, &step, Some(&mut *st))
                        .await?,
                ]
            };
            for res in group_results {
                results.push(Some(res));
            }
        }
        // Write todos back.
        st.todos = ctx.todos.get();
        let out: Vec<ToolResult> = results.into_iter().flatten().collect();
        Ok(out)
    }

    /// The per-call pipeline (spec §5.2): validate → permission → hooks →
    /// execute (runtime-owned) → spill → post hook. `st` is only set for
    /// sequential calls (durable tools need it for handoff building and
    /// budget deduction; parallel read-only batches never touch it).
    #[allow(clippy::too_many_arguments)]
    async fn run_one<R: AgentRuntime>(
        &self,
        rt: &R,
        ctx: &ToolContext,
        permissions: &PermissionPolicy,
        hooks: &HookRegistry,
        call: &ToolUse,
        step: &str,
        mut st: Option<&mut LoopState>,
    ) -> Result<ToolResult, HarnessError> {
        let started = rt.now();
        let finish = |rt: &R, res: ToolResult| {
            rt.emit(AgentEvent::ToolFinished {
                id: call.id.clone(),
                is_error: res.is_error,
                duration_ms: 0,
                output_preview: preview(&res.text()),
            });
            Ok(res)
        };

        let Some(tool) = self.get(&call.name) else {
            return finish(
                rt,
                ToolResult::error(
                    &call.id,
                    format!(
                        "unknown tool `{}`. Available: {}",
                        call.name,
                        self.tools.keys().cloned().collect::<Vec<_>>().join(", ")
                    ),
                ),
            );
        };
        let spec = tool.spec().clone();
        rt.emit(AgentEvent::ToolStarted {
            id: call.id.clone(),
            name: call.name.clone(),
            input_preview: preview(&call.input.to_string()),
        });
        let _ = started;

        // 1. Validate against the input schema.
        let mut input = call.input.clone();
        if let Err(violations) = tool.validate(&input) {
            return finish(rt, ToolResult::error(&call.id, violations));
        }

        // 2. Permission.
        match permissions.decide(&spec, call) {
            Decision::Deny(reason) => {
                return finish(
                    rt,
                    ToolResult::error(
                        &call.id,
                        format!(
                            "denied by policy: {reason}. Do not retry; choose another approach."
                        ),
                    ),
                );
            }
            Decision::Ask(prompt)
                if {
                    let scope = crate::permissions::approval_scope(&call.name, &call.input);
                    rt.session_allows(&scope)
                        || st
                            .as_ref()
                            .is_some_and(|s| s.session_allow.contains(&scope))
                } =>
            {
                let _ = prompt;
            }
            Decision::Ask(prompt) => {
                let (action, risk, prompt) = approval_request_view(call, &spec, prompt);
                rt.emit(AgentEvent::ApprovalRequested {
                    awakeable_id: call.id.clone(),
                    action: action.clone(),
                    risk,
                });
                match rt
                    .await_approval(ApprovalRequest {
                        action,
                        prompt,
                        risk,
                    })
                    .await
                {
                    Ok(ApprovalDecision::Deny(reason)) => {
                        return finish(rt, ToolResult::error(&call.id, rejection_text(&reason)));
                    }
                    Ok(ApprovalDecision::Allow) => {
                        // Remembering `request_approval` would skip every later
                        // explicit ask. Remember only the concrete tool.
                        if rt.take_remember() && call.name != "request_approval" {
                            let scope = crate::permissions::approval_scope(&call.name, &call.input);
                            rt.remember_allow(&scope);
                            if let Some(state) = st.as_mut() {
                                state.session_allow.insert(scope);
                            }
                        }
                    }
                    Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                    Err(e) => {
                        return finish(
                            rt,
                            ToolResult::error(&call.id, format!("approval failed: {e}")),
                        );
                    }
                }
            }
            Decision::Allow => {}
        }

        // 3. Hooks: Block / Modify.
        match hooks.on_pre_tool_use(call).await {
            Ok(crate::hooks::PreToolDecision::Block(reason)) => {
                return finish(
                    rt,
                    ToolResult::error(&call.id, format!("blocked by hook: {reason}")),
                );
            }
            Ok(crate::hooks::PreToolDecision::Modify(new_input)) => {
                if let Err(violations) = tool.validate(&new_input) {
                    return finish(rt, ToolResult::error(&call.id, violations));
                }
                input = new_input;
            }
            Ok(crate::hooks::PreToolDecision::Continue) => {}
            Err(e) => return finish(rt, ToolResult::error(&call.id, format!("hook error: {e}"))),
        }

        // 3b. Durable tools dispatch through the runtime (spec §5.1): the
        // service call runs in the handler context — NEVER inside a journaled
        // `ctx.run` closure.
        if spec.kind == ToolKind::Durable {
            return finish(
                rt,
                self.dispatch_durable(rt, ctx, permissions, st, call).await,
            );
        }

        // 4. Execute through the runtime (timeout inside; Restate journals it).
        // Note: `input` may have been rewritten by a Modify hook.
        let mut effective_call = call.clone();
        effective_call.input = input.clone();
        let mut result = rt
            .run_local_tool(step, &effective_call, tool.clone(), ctx)
            .await;

        // 5. Truncate/spill (spec §5.4).
        if let Err(e) = spill_result(
            ctx.artifacts.as_ref(),
            &ctx.session_id,
            &mut result,
            spec.max_output_tokens,
        ) {
            tracing::warn!("spill failed for {}: {e}", call.id);
        }

        // 6. Post hook (may append context, never rewrite history).
        if let Err(e) = hooks.on_post_tool_use(call, &result).await {
            tracing::warn!("post_tool_use hook error for {}: {e}", call.id);
        }

        finish(rt, result)
    }

    /// Durable tool dispatch (spec §5.1, phase-04/05 plans): builds the
    /// handoff from the parent's state and delegates to the runtime — the
    /// ONLY path that may call `rt.spawn_subagent` or set the escalation
    /// flag.
    async fn dispatch_durable<R: AgentRuntime>(
        &self,
        rt: &R,
        ctx: &ToolContext,
        permissions: &PermissionPolicy,
        st: Option<&mut LoopState>,
        call: &ToolUse,
    ) -> ToolResult {
        match call.name.as_str() {
            "spawn_subagent" => {
                self.spawn_subagent_dispatch(rt, ctx, permissions, st, call)
                    .await
            }
            "request_approval" => {
                let (action, _, _) = crate::tools::request_approval::approval_view(&call.input);
                if action.is_empty() {
                    return ToolResult::error(&call.id, "action is required");
                }
                ToolResult::ok(&call.id, format!("approved: {action}"))
            }
            "escalate_to_plan" => {
                let Some(st) = st else {
                    // Durable tools are never read-only → never in a
                    // parallel group.
                    return ToolResult::error(
                        &call.id,
                        "internal: escalate_to_plan dispatched without loop state",
                    );
                };
                st.orchestrate = true;
                let reason = call.input["reason"].as_str().unwrap_or("(no reason given)");
                ToolResult::ok(
                    &call.id,
                    format!(
                        "escalated to plan-driven orchestrated mode (reason: {reason}). \
                         The session will re-run this goal through Planner → workers → \
                         deterministic checks → Judge after the current loop settles."
                    ),
                )
            }
            other => ToolResult::error(
                &call.id,
                format!("durable tool `{other}` has no runtime dispatch path"),
            ),
        }
    }

    /// Build the [`SubagentHandoff`] and call the Worker service through the
    /// runtime (phase-04 plan). Child usage is deducted from the parent's
    /// `st.usage` so parent budgets tighten (phase-04 plan §budgets).
    async fn spawn_subagent_dispatch<R: AgentRuntime>(
        &self,
        rt: &R,
        ctx: &ToolContext,
        permissions: &PermissionPolicy,
        st: Option<&mut LoopState>,
        call: &ToolUse,
    ) -> ToolResult {
        let Some(st) = st else {
            // Durable tools are never read-only → never in a parallel group.
            return ToolResult::error(
                &call.id,
                "internal: durable tool dispatched without loop state".to_string(),
            );
        };
        let Some(spawn) = self.spawn.clone() else {
            return ToolResult::error(
                &call.id,
                "spawn_subagent is not configured for this loop (no spawnable agents.yaml definitions)"
                    .to_string(),
            );
        };
        // Depth gate (phase-04 plan §recursion policy): the main session
        // agent (depth 0) may spawn; children (depth 1) may not.
        if st.depth >= spawn.limits.max_spawn_depth {
            return ToolResult::error(
                &call.id,
                format!(
                    "max spawn depth reached (depth {}) — subagents cannot spawn subagents in v1",
                    st.depth
                ),
            );
        }
        let agent_type = call.input["agent_type"].as_str().unwrap_or_default();
        let Some(def) = spawn.agents.definition(agent_type) else {
            return ToolResult::error(
                &call.id,
                format!(
                    "unknown agent type `{agent_type}` (available: {})",
                    spawn.agents.spawnable_types().join(", ")
                ),
            );
        };
        let task = call.input["task"].as_str().unwrap_or_default().to_string();
        let subagent_id = rt.uuid().to_string();
        let cost_so_far = spawn.price.cost_usd(
            st.usage.input_tokens,
            st.usage.cached_input_tokens,
            st.usage.output_tokens,
        );
        let handoff = SubagentHandoff {
            parent_session_id: st.session_id.clone(),
            subagent_id,
            agent_type: agent_type.to_string(),
            task,
            context_summary: build_handoff_summary(st),
            artifacts: Vec::new(),
            depth: st.depth + 1,
            budget_remaining: Budget {
                turns: spawn.limits.max_turns.saturating_sub(st.turn),
                max_total_tokens: spawn
                    .limits
                    .max_total_tokens
                    .saturating_sub(st.total_tokens()),
                max_cost_usd: (spawn.limits.max_cost_usd - cost_so_far).max(0.0),
            },
            parent_policy: permissions.snapshot(),
            parent_sandbox: ctx.sandbox.clone().into(),
            workspace: def.workspace,
            workspace_path: None,
        };
        let report = match rt.spawn_subagent(handoff).await {
            Ok(report) => report,
            Err(e) => {
                return ToolResult::error(&call.id, format!("subagent call failed: {e}"));
            }
        };
        // Child usage tightens the parent budget (phase-04 plan §budgets).
        st.usage.add(&report.usage);
        let text = report.render_tool_result();
        match report.status {
            SubagentStatus::Success | SubagentStatus::Incomplete => ToolResult::ok(&call.id, text),
            SubagentStatus::Failed | SubagentStatus::Cancelled => ToolResult::error(&call.id, text),
        }
    }
}

/// Condensed parent state for the child's first user message (phase-04 plan
/// §context firewall): the goal plus a progress digest of assistant text and
/// tool-call NAMES — never raw tool output dumps.
pub fn build_handoff_summary(st: &LoopState) -> String {
    const ITEM_CAP: usize = 200;
    const LINES_CAP: usize = 30;
    const SUMMARY_CAP: usize = 4_000;

    let goal = st
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .and_then(|m| m.text())
        .unwrap_or("(no goal recorded)");

    let mut lines: Vec<String> = Vec::new();
    for m in &st.messages {
        match m.role {
            Role::Assistant => {
                if let Some(t) = m.text() {
                    lines.push(format!("assistant: {}", truncate_chars(t, ITEM_CAP)));
                }
                for block in m.tool_uses() {
                    if let ContentBlock::ToolUse { name, .. } = block {
                        lines.push(format!("tool call: {name}"));
                    }
                }
            }
            // Tool outputs are elided — the child gets summaries only.
            Role::Tool => lines.push("(tool results elided)".to_string()),
            _ => {}
        }
    }
    lines.reverse();

    let mut out = String::new();
    out.push_str("## Goal (parent)\n");
    out.push_str(truncate_chars(goal, 1_000));
    out.push_str("\n\n## Progress (parent)\n");
    for line in lines.into_iter().take(LINES_CAP) {
        out.push_str(&line);
        out.push('\n');
    }
    truncate_chars(&out, SUMMARY_CAP).to_string()
}

fn truncate_chars(s: &str, cap: usize) -> &str {
    match s.char_indices().nth(cap) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn approval_request_view(
    call: &ToolUse,
    spec: &crate::tools::spec::ToolSpec,
    prompt: String,
) -> (String, RiskLevel, String) {
    if call.name == "request_approval" {
        let (action, risk, details) = crate::tools::request_approval::approval_view(&call.input);
        let action = if action.is_empty() {
            call.name.clone()
        } else {
            action
        };
        let prompt = if details.is_empty() {
            prompt
        } else {
            format!("{prompt}\n{details}")
        };
        (action, risk, prompt)
    } else {
        (call.name.clone(), risk_of(spec), prompt)
    }
}

/// A person rejected the call. Keep their wording; other denies stay a
/// policy observation the model must not retry.
fn rejection_text(reason: &str) -> String {
    if reason.starts_with("rejected by ") {
        reason.to_string()
    } else {
        format!("denied: {reason}. Do not retry; choose another approach.")
    }
}

fn risk_of(spec: &crate::tools::spec::ToolSpec) -> RiskLevel {
    if spec.annotations.open_world {
        RiskLevel::High
    } else if spec.annotations.destructive {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
    }
}

fn preview(text: &str) -> String {
    text.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentDefinition;
    use crate::permissions::Decision;
    use crate::tools::spec::{ToolAnnotations, ToolError, ToolKind, ToolOutput, ToolSpec};
    use the_loop_types::WorkspaceMode;

    struct Named {
        spec: ToolSpec,
    }

    impl Named {
        fn new(name: &str) -> Self {
            Self {
                spec: ToolSpec {
                    name: name.to_string(),
                    description: format!("tool {name}"),
                    input_schema: serde_json::json!({"type": "object"}),
                    annotations: ToolAnnotations {
                        read_only: false,
                        destructive: true,
                        idempotent: false,
                        open_world: true,
                    },
                    kind: ToolKind::Local,
                    timeout: std::time::Duration::from_secs(5),
                    max_output_tokens: 100,
                },
            }
        }
    }

    #[async_trait::async_trait]
    impl Tool for Named {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new("ok"))
        }
    }

    #[test]
    fn deferred_loading_threshold() {
        let mut registry = ToolRegistry::new(Arc::new(SkillsIndex::default()));
        let tools: Vec<Arc<dyn Tool>> = (0..21)
            .map(|i| Arc::new(Named::new(&format!("mcp__s__t{i:02}"))) as Arc<dyn Tool>)
            .collect();
        assert!(registry.register_mcp(tools, 20));
        assert_eq!(registry.names(), vec!["search_tools".to_string()]);
        assert!(registry.get("mcp__s__t00").is_none());
        let deferred = registry.deferred.clone().unwrap();
        let activated = deferred.activate("t00");
        assert_eq!(activated, vec!["mcp__s__t00".to_string()]);
        assert!(registry.names().contains(&"mcp__s__t00".to_string()));
        assert!(registry.get("mcp__s__t00").is_some());
        let wired = registry.wire_tools(Some(&["mcp__s__*".to_string()]));
        assert!(wired.iter().any(|t| t.name == "mcp__s__t00"));
        assert!(!wired.iter().any(|t| t.name == "search_tools"));
    }

    #[test]
    fn glob_allowlist_wires_matching_tools() {
        let mut registry = ToolRegistry::new(Arc::new(SkillsIndex::default()));
        registry.register(Arc::new(Named::new("mcp__git__status")));
        registry.register(Arc::new(Named::new("mcp__slack__post")));
        let allow = vec!["mcp__git__*".to_string()];
        let wired: Vec<_> = registry
            .wire_tools(Some(&allow))
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(wired, vec!["mcp__git__status".to_string()]);

        let def = AgentDefinition {
            description: "t".into(),
            model: "fast".into(),
            system_prompt_file: "p.md".into(),
            workspace: WorkspaceMode::Shared,
            allow: allow.clone(),
            deny: Vec::new(),
            max_turns: 2,
            report_max_tokens: 100,
        };
        let policy = def.policy_denying_others(&registry);
        let git = registry.get("mcp__git__status").unwrap().spec().clone();
        let slack = registry.get("mcp__slack__post").unwrap().spec().clone();
        let call = |name: &str| ToolUse {
            id: "1".into(),
            name: name.into(),
            input: serde_json::json!({}),
        };
        assert!(matches!(
            policy.decide(&git, &call("mcp__git__status")),
            Decision::Allow
        ));
        assert!(matches!(
            policy.decide(&slack, &call("mcp__slack__post")),
            Decision::Deny(_)
        ));
        assert!(registry.validate_agent_tools(&def).is_ok());
    }

    #[test]
    fn rejection_text_keeps_the_person_wording() {
        assert_eq!(
            rejection_text("rejected by ada: run tests first"),
            "rejected by ada: run tests first"
        );
        assert_eq!(
            rejection_text("policy"),
            "denied: policy. Do not retry; choose another approach."
        );
    }
}
