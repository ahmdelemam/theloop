//! `ToolRegistry` + batch execution (spec §5.3): consecutive read-only calls
//! run in parallel (capped), writes run alone in order; results come back in
//! original call order, exactly one per call — including deny/timeout errors.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::join_all;
use the_loop_llm::ToolSpecWire;
use the_loop_types::AgentEvent;

use crate::error::HarnessError;
use crate::hooks::HookRegistry;
use crate::permissions::{Decision, PermissionPolicy};
use crate::runtime::{AgentRuntime, ApprovalDecision, ApprovalRequest};
use crate::state::LoopState;
use crate::tools::output::spill_result;
use crate::tools::skills::SkillsIndex;
use crate::tools::spec::{Tool, ToolContext, ToolResult, ToolUse};
use the_loop_types::RiskLevel;

/// All builtin tools, keyed by name (BTreeMap → deterministic wire order).
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    skills: Arc<SkillsIndex>,
}

impl ToolRegistry {
    pub fn new(skills: Arc<SkillsIndex>) -> Self {
        Self {
            tools: BTreeMap::new(),
            skills,
        }
    }

    /// The 8 builtin tools (phase-02 plan tool table).
    pub fn builtin(skills: Arc<SkillsIndex>) -> Self {
        let mut registry = Self::new(skills);
        registry.register(Arc::new(crate::tools::read_file::ReadFileTool::new()));
        registry.register(Arc::new(crate::tools::edit_file::EditFileTool::new()));
        registry.register(Arc::new(crate::tools::write_file::WriteFileTool::new()));
        registry.register(Arc::new(crate::tools::glob_search::GlobSearchTool::new()));
        registry.register(Arc::new(crate::tools::grep::GrepTool::new()));
        registry.register(Arc::new(crate::tools::shell::ShellTool::new()));
        registry.register(Arc::new(crate::tools::todos::WriteTodosTool::new()));
        registry.register(Arc::new(crate::tools::skills::LoadSkillTool::new()));
        registry
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name.clone(), tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn skills(&self) -> &Arc<SkillsIndex> {
        &self.skills
    }

    /// Wire specs, sorted by name (spec §6.1), filtered by the agent's tool
    /// allowlist when one is set.
    pub fn wire_tools(&self, allowlist: Option<&[String]>) -> Vec<ToolSpecWire> {
        self.tools
            .iter()
            .filter(|(name, _)| {
                allowlist
                    .map(|allowed| allowed.iter().any(|a| a == *name))
                    .unwrap_or(true)
            })
            .map(|(name, tool)| ToolSpecWire {
                name: name.clone(),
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
                // Cap concurrency at max_parallel_tools.
                let mut chunked = Vec::new();
                for chunk in group.chunks(max_parallel.max(1)) {
                    let futures: Vec<_> = chunk
                        .iter()
                        .map(|call| {
                            let step = format!("tool.{}.{}.{}", st.turn, call.name, call.id);
                            async move {
                                self.run_one(rt, ctx_ref, permissions, hooks, call, &step)
                                    .await
                            }
                        })
                        .collect();
                    chunked.extend(join_all(futures).await);
                }
                chunked
            } else {
                let call = group[0];
                let step = format!("tool.{}.{}.{}", st.turn, call.name, call.id);
                vec![
                    self.run_one(rt, ctx_ref, permissions, hooks, call, &step)
                        .await,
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
    /// execute (runtime-owned) → spill → post hook.
    async fn run_one<R: AgentRuntime>(
        &self,
        rt: &R,
        ctx: &ToolContext,
        permissions: &PermissionPolicy,
        hooks: &HookRegistry,
        call: &ToolUse,
        step: &str,
    ) -> ToolResult {
        let started = rt.now();
        let finish = |rt: &R, res: ToolResult| {
            rt.emit(AgentEvent::ToolFinished {
                id: call.id.clone(),
                is_error: res.is_error,
                duration_ms: 0,
                output_preview: preview(&res.text()),
            });
            res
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
            Decision::Ask(prompt) => {
                let risk = risk_of(&spec);
                rt.emit(AgentEvent::ApprovalRequested {
                    awakeable_id: call.id.clone(),
                    action: call.name.clone(),
                    risk,
                });
                match rt
                    .await_approval(ApprovalRequest {
                        action: call.name.clone(),
                        prompt,
                        risk,
                    })
                    .await
                {
                    Ok(ApprovalDecision::Deny(reason)) => {
                        return finish(
                            rt,
                            ToolResult::error(
                                &call.id,
                                format!("denied: {reason}. Do not retry; choose another approach."),
                            ),
                        );
                    }
                    Ok(ApprovalDecision::Allow) => {}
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

        // 4. Execute through the runtime (timeout inside; Restate journals it).
        // Note: `input` may have been rewritten by a Modify hook.
        let mut effective_call = call.clone();
        effective_call.input = input.clone();
        let mut result = rt
            .run_local_tool(step, &effective_call, tool.as_ref(), ctx)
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
