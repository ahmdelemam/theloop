//! `Worker` — the subagent execution service (phase-04 plan §Worker).
//!
//! A plain Restate service (no K/V state — the parent's sandbox handle and
//! budget ride IN the handoff). `execute` drives the SAME [`QueryLoop::drive`]
//! the parent uses — never a second loop — bounded by the handoff budget and
//! the agent definition's `max_turns`.
//!
//! Error contract (phase-04 plan, hard rule 4): loop failures and refusals
//! return as `SubagentReport { status: Failed }` VALUES; only auth/config
//! problems (unknown agent type, depth over the cap) are terminal handler
//! errors. Cancellation (409 from the SDK) returns a `Cancelled` report after
//! a best-effort sandbox teardown.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use restate_sdk::prelude::*;
use the_loop_harness::{
    AgentRuntime, ApprovalDecision, ApprovalRequest, HarnessError, Limits, LoopState, QueryLoop,
    RunOutcome, SubagentHandoff, SubagentReport, Tool, ToolContext, ToolResult, ToolUse,
};
use the_loop_llm::{LlmError, LlmErrorKind, ModelRequest};
use the_loop_sandbox::{SandboxBackend, SandboxCreateOptions, SandboxHandle};
use the_loop_types::{Message, SubagentStatus, TaskStatus, WorkspaceMode};
use uuid::Uuid;

use crate::app::AppState;
use crate::runtime::{llm_to_handler, terminal_is_cancelled};

/// The Worker service. Named per the phase-04 plan; the generated client is
/// `WorkerClient`.
pub struct Worker(pub Arc<AppState>);

#[service]
impl Worker {
    /// Run one subagent invocation: validate config gates (terminal), attach
    /// the sandbox (parent's for Shared*, fresh journaled one for Isolated),
    /// drive the loop, build the capped report, tear down Isolated sandboxes.
    #[handler]
    async fn execute(
        &self,
        ctx: Context<'_>,
        Json(handoff): Json<SubagentHandoff>,
    ) -> Result<Json<SubagentReport>, HandlerError> {
        let app = self.0.clone();
        app.record_invocation(ctx.invocation_id());

        // Config gates are TERMINAL handler errors (rule 4): retrying them
        // can never help.
        let def = {
            let agents = app.agents.lock().expect("agents lock poisoned");
            agents
                .definition(&handoff.agent_type)
                .cloned()
                .ok_or_else(|| {
                    TerminalError::new(format!("unknown agent type `{}`", handoff.agent_type))
                })?
        };
        if handoff.depth > app.limits.max_spawn_depth {
            return Err(TerminalError::new(format!(
                "max spawn depth exceeded: handoff depth {} > {}",
                handoff.depth, app.limits.max_spawn_depth
            ))
            .into());
        }

        // Child loop (cached per agent type) + per-invocation policy/limits:
        // effective policy = agent YAML ∩ parent snapshot (deny wins),
        // effective limits = agent max_turns ∩ parent's granted budget.
        let base = app
            .subagent_loop(&handoff.agent_type)
            .await
            .map_err(TerminalError::new)?;
        let policy = Arc::new(base.permissions.intersect(&handoff.parent_policy));
        let limits = effective_limits(&base.limits, &handoff.budget_remaining);
        let loop_ = Arc::new(base.with_runtime_config(policy, limits));

        let rt = WorkerRuntime::new(&ctx, app.clone(), loop_.clone()).await?;
        let mut isolated = false;
        match handoff.workspace {
            WorkspaceMode::Isolated => {
                // Journaled get-or-create keyed by the subagent id
                // (deterministic — spec §8); destroyed before returning.
                let handle = ensure_isolated_sandbox(&ctx, app.clone(), &loop_, &handoff).await?;
                rt.attach_sandbox(handle);
                isolated = true;
            }
            // Shared* attaches the PARENT's sandbox. A child never destroys a
            // Shared* sandbox — the parent settles its own lifecycle.
            WorkspaceMode::SharedReadOnly | WorkspaceMode::Shared => {
                rt.attach_sandbox(handoff.parent_sandbox.clone().into());
            }
        }

        // Child state: frozen system prompt; task + condensed parent context
        // go in the FIRST user message (context firewall, spec §13).
        let mut st = LoopState::new_subagent(&handoff, &loop_.agent.name, rt.now());
        st.system_prompt = loop_.agent.system_prompt.clone();
        st.status = TaskStatus::Running;
        st.push(Message::user(format!(
            "## Task\n{}\n\n## Context from parent\n{}",
            handoff.task, handoff.context_summary
        )));

        // Drive the ONE loop. WorkerRuntime never yields (bounded runs).
        let outcome = loop_.drive(&rt, &mut st).await;
        let report = match outcome {
            Err(HarnessError::Cancelled) => {
                // The invocation is cancelled: durable steps would 409, so
                // the isolated teardown is a best-effort PLAIN backend call
                // (idempotent destroy; no replay will ever re-run this path).
                if isolated {
                    let _ = destroy_best_effort(app.clone(), &rt).await;
                }
                return Ok(Json(cancelled_report(&handoff, &st, rt.written_files())));
            }
            other => build_report(&rt, &handoff, &st, other, def.report_max_tokens).await,
        };

        // Isolated teardown: journaled, idempotent (spec §8).
        if isolated {
            destroy_isolated_sandbox(&ctx, app.clone(), &rt).await?;
        }
        Ok(Json(report))
    }
}

/// Effective child limits (phase-04 plan §budgets): the agent's own `max_turns`
/// (already set on the base loop) intersected with the parent's granted turn
/// budget; token/cost budgets are the parent's remaining slice.
fn effective_limits(base: &Limits, budget: &the_loop_types::Budget) -> Limits {
    let mut limits = base.clone();
    limits.max_turns = base.max_turns.min(budget.turns);
    limits.max_total_tokens = budget.max_total_tokens;
    limits.max_cost_usd = budget.max_cost_usd;
    limits
}

/// Journaled, idempotent create of the child's isolated sandbox (spec §8).
async fn ensure_isolated_sandbox(
    ctx: &Context<'_>,
    app: Arc<AppState>,
    loop_: &QueryLoop,
    handoff: &SubagentHandoff,
) -> Result<SandboxHandle, HandlerError> {
    let workspace_mount = handoff
        .workspace_path
        .as_ref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| loop_.sandbox.workspace_mount.clone());
    let opts = SandboxCreateOptions {
        session_id: handoff.subagent_id.clone(),
        agent_id: Some(handoff.agent_type.clone()),
        image: loop_.sandbox.image.clone(),
        workspace_mount,
        env: std::collections::BTreeMap::new(),
        network: loop_.sandbox.network,
        memory_limit_mb: loop_.sandbox.memory_limit_mb,
        cpu_quota: loop_.sandbox.cpu_quota,
    };
    let backend = app.sandbox.clone();
    let retry = app.sandbox_retry.clone();
    let handle: Json<SandboxHandle> = ctx
        .run(move || {
            let backend = backend.clone();
            let opts = opts.clone();
            async move {
                backend
                    .create(opts)
                    .await
                    .map(Json)
                    .map_err(HandlerError::from)
            }
        })
        .name("subagent.sandbox.create")
        .retry_policy(retry)
        .await?;
    Ok(handle.into_inner())
}

/// Journaled, idempotent destroy of the child's isolated sandbox (spec §8).
async fn destroy_isolated_sandbox(
    ctx: &Context<'_>,
    app: Arc<AppState>,
    rt: &WorkerRuntime<'_, '_>,
) -> Result<(), HandlerError> {
    let Some(handle) = rt.take_sandbox() else {
        return Ok(());
    };
    let backend = app.sandbox.clone();
    let retry = app.sandbox_retry.clone();
    let _: Json<()> = ctx
        .run(move || {
            let backend = backend.clone();
            let handle = handle.clone();
            async move {
                backend
                    .destroy(&handle)
                    .await
                    .map(Json)
                    .map_err(HandlerError::from)
            }
        })
        .name("subagent.sandbox.destroy")
        .retry_policy(retry)
        .await?;
    Ok(())
}

/// Best-effort teardown on the CANCELLED path: plain backend call (no
/// journal — this invocation can never replay), idempotent destroy.
async fn destroy_best_effort(app: Arc<AppState>, rt: &WorkerRuntime<'_, '_>) -> Result<(), ()> {
    let Some(handle) = rt.take_sandbox() else {
        return Ok(());
    };
    app.sandbox.destroy(&handle).await.map_err(|_| ())
}

/// `SubagentReport { status: Cancelled }` (phase-04 plan: values, not errors).
fn cancelled_report(
    handoff: &SubagentHandoff,
    st: &LoopState,
    files_changed: Vec<String>,
) -> SubagentReport {
    SubagentReport {
        subagent_id: handoff.subagent_id.clone(),
        agent_type: handoff.agent_type.clone(),
        status: SubagentStatus::Cancelled,
        summary: "(cancelled before completion)".to_string(),
        artifacts: Vec::new(),
        files_changed,
        usage: st.usage,
        error: Some("cancelled".to_string()),
    }
}

/// Build the report (phase-04 plan §Worker/§summary compression):
/// `Done`/`Incomplete` carry the wrap text; `Failed` carries the reason.
/// Summaries longer than `4 × report_max_tokens` chars go through one LLM
/// summarization step (journaled via `rt.llm`); everything is then capped at
/// `report_max_tokens` chars.
async fn build_report(
    rt: &WorkerRuntime<'_, '_>,
    handoff: &SubagentHandoff,
    st: &LoopState,
    outcome: Result<RunOutcome, HarnessError>,
    report_max_tokens: usize,
) -> SubagentReport {
    let (status, raw, error): (SubagentStatus, String, Option<String>) = match outcome {
        Ok(RunOutcome::Done(answer)) => (SubagentStatus::Success, answer.text, None),
        Ok(RunOutcome::Incomplete(wrap)) => (
            SubagentStatus::Incomplete,
            wrap.summary,
            Some(wrap.trigger.describe().to_string()),
        ),
        Ok(RunOutcome::Failed(reason)) => (SubagentStatus::Failed, String::new(), Some(reason)),
        Ok(RunOutcome::Cancelled) => (
            SubagentStatus::Cancelled,
            String::new(),
            Some("cancelled".to_string()),
        ),
        Ok(RunOutcome::Yielded) => {
            unreachable!("WorkerRuntime::should_yield is always false")
        }
        Err(e) => (SubagentStatus::Failed, String::new(), Some(e.to_string())),
    };

    // Summarize only when the raw text is large (phase-04 plan: skip the LLM
    // when the final answer is < 4x the cap); otherwise return as-is.
    let summary = if raw.chars().count() > report_max_tokens.saturating_mul(4) {
        rt.summarize(&raw, report_max_tokens).await
    } else {
        raw
    };
    let summary = truncate_chars(&summary, report_max_tokens).to_string();

    SubagentReport {
        subagent_id: handoff.subagent_id.clone(),
        agent_type: handoff.agent_type.clone(),
        status,
        summary,
        artifacts: Vec::new(),
        files_changed: rt.written_files(),
        usage: st.usage,
        error,
    }
}

fn truncate_chars(s: &str, cap: usize) -> &str {
    match s.char_indices().nth(cap) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// The child's [`AgentRuntime`] (phase-04 plan §Worker): every side effect is
/// a named `ctx.run` step with a retry policy; time/UUIDs come from journaled
/// sources. No K/V state (plain service) — `checkpoint` is a no-op, the
/// invocation journal IS the durable record. NEVER yields segments.
pub struct WorkerRuntime<'a, 'ctx> {
    ctx: &'a Context<'ctx>,
    app: Arc<AppState>,
    loop_: Arc<QueryLoop>,
    handle: Mutex<Option<SandboxHandle>>,
    /// Workspace-relative paths the child wrote (report `files_changed`).
    written: Mutex<BTreeSet<String>>,
    now: DateTime<Utc>,
    uuid_seed: u64,
    uuid_counter: AtomicU64,
}

impl<'a, 'ctx> WorkerRuntime<'a, 'ctx> {
    pub async fn new(
        ctx: &'a Context<'ctx>,
        app: Arc<AppState>,
        loop_: Arc<QueryLoop>,
    ) -> Result<Self, HandlerError> {
        let now_millis: i64 = ctx
            .run(|| async { Ok::<_, HandlerError>(chrono::Utc::now().timestamp_millis()) })
            .name("time.init")
            .await?;
        let now = DateTime::<Utc>::from_timestamp_millis(now_millis).unwrap_or_default();
        Ok(Self {
            ctx,
            app,
            loop_,
            handle: Mutex::new(None),
            written: Mutex::new(BTreeSet::new()),
            now,
            uuid_seed: ctx.random_seed(),
            uuid_counter: AtomicU64::new(0),
        })
    }

    /// Take the sandbox handle out (terminal teardown: destroy once).
    pub fn take_sandbox(&self) -> Option<SandboxHandle> {
        self.handle.lock().expect("sandbox lock poisoned").take()
    }

    /// Sorted paths the child wrote (deterministic report order).
    pub fn written_files(&self) -> Vec<String> {
        self.written
            .lock()
            .expect("written lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// One journaled LLM summarization step (phase-04 plan §summary
    /// compression) — runs through the same retry classification as every
    /// other LLM step.
    async fn summarize(&self, raw: &str, max_tokens: usize) -> String {
        let req = ModelRequest::new(
            &self.loop_.agent.model_id,
            "You condense subagent results for a parent agent.",
        )
        .with_messages(vec![Message::user(format!(
            "Summarize the following subagent output as concise bullets. \
             Max {max_tokens} tokens. Keep file paths, findings, and next steps.\n\n{raw}"
        ))])
        .with_max_output_tokens((max_tokens as u32).clamp(256, 4_096));
        match self.llm("llm.report.summary", req).await {
            Ok(resp) => resp.message.text().unwrap_or(raw).to_string(),
            Err(_) => truncate_chars(raw, max_tokens).to_string(),
        }
    }
}

impl AgentRuntime for WorkerRuntime<'_, '_> {
    async fn llm(
        &self,
        step: &str,
        req: ModelRequest,
    ) -> Result<the_loop_types::ModelResponse, HarnessError> {
        let provider = self
            .app
            .llm_for(&self.loop_.agent.model_provider)
            .map_err(|e| HarnessError::Config(e.to_string()))?;
        let retry: RunRetryPolicy = self.app.llm_retry.clone();
        let price = self.loop_.agent.price;
        let provider_name = self.loop_.agent.model_provider.clone();
        let step_name = step.to_string();
        let result: Result<Json<the_loop_types::ModelResponse>, TerminalError> = self
            .ctx
            .run({
                let provider = provider.clone();
                let req = req.clone();
                move || {
                    let provider = provider.clone();
                    let req = req.clone();
                    let provider_name = provider_name.clone();
                    let step_name = step_name.clone();
                    async move {
                        let resp = provider.complete(req, None).await.map_err(llm_to_handler)?;
                        let cost = price.cost_usd(
                            resp.usage.input_tokens,
                            resp.usage.cached_input_tokens,
                            resp.usage.output_tokens,
                        );
                        the_loop_harness::observe_chat(&step_name, &provider_name, &resp, cost);
                        Ok(Json(resp))
                    }
                }
            })
            .name(step)
            .retry_policy(retry)
            .await;
        match result {
            Ok(resp) => Ok(resp.into_inner()),
            Err(terminal) if terminal_is_cancelled(&terminal) => Err(HarnessError::Cancelled),
            Err(terminal) => Err(HarnessError::Llm(LlmError::new(
                LlmErrorKind::Transient,
                format!("LLM step failed after Restate retries: {terminal}"),
            ))),
        }
    }

    async fn run_local_tool(
        &self,
        step: &str,
        call: &ToolUse,
        tool: Arc<dyn Tool>,
        ctx: &ToolContext,
    ) -> ToolResult {
        // Track writes for the report's `files_changed` (phase-04 plan).
        if call.name == "write_file" || call.name == "edit_file" {
            if let Some(path) = call.input["path"].as_str() {
                self.written
                    .lock()
                    .expect("written lock poisoned")
                    .insert(path.to_string());
            }
        }
        let retry: RunRetryPolicy = self.app.tool_retry.clone();
        let result: Result<Json<ToolResult>, TerminalError> = self
            .ctx
            .run({
                let tool = tool.clone();
                let call = call.clone();
                let ctx = ctx.clone();
                move || {
                    let tool = tool.clone();
                    let call = call.clone();
                    let ctx = ctx.clone();
                    async move {
                        let timeout = tool.spec().timeout;
                        let out =
                            tokio::time::timeout(timeout, tool.execute(&ctx, call.input.clone()))
                                .await;
                        match out {
                            Err(_elapsed) => {
                                the_loop_harness::observe_tool(&call.name, &call.id, true);
                                Ok(Json(ToolResult::error(
                                    &call.id,
                                    format!("timed out after {}s", timeout.as_secs()),
                                )))
                            }
                            Ok(Err(the_loop_harness::ToolError::Infra(msg))) => {
                                Err(restate_sdk::prelude::HandlerError::from(
                                    the_loop_sandbox::SandboxError::Other(msg),
                                ))
                            }
                            Ok(Err(e)) => {
                                the_loop_harness::observe_tool(&call.name, &call.id, true);
                                Ok(Json(ToolResult::error(&call.id, e.to_string())))
                            }
                            Ok(Ok(output)) => {
                                the_loop_harness::observe_tool(&call.name, &call.id, false);
                                Ok(Json(ToolResult::ok(&call.id, output.text)))
                            }
                        }
                    }
                }
            })
            .name(step)
            .retry_policy(retry)
            .await;
        match result {
            Ok(res) => res.into_inner(),
            Err(terminal) if terminal_is_cancelled(&terminal) => {
                ToolResult::error(&call.id, "cancelled")
            }
            Err(terminal) => ToolResult::error(
                &call.id,
                format!("sandbox unreachable after Restate retries: {terminal}"),
            ),
        }
    }

    async fn spawn_subagent(
        &self,
        _handoff: SubagentHandoff,
    ) -> Result<SubagentReport, HarnessError> {
        // Children never spawn (phase-04 plan §recursion policy): the YAML
        // deny list removes the tool; this is defense in depth.
        Err(HarnessError::Tool(
            "subagents cannot spawn subagents (max spawn depth reached)".to_string(),
        ))
    }

    async fn await_approval(
        &self,
        _req: ApprovalRequest,
    ) -> Result<ApprovalDecision, HarnessError> {
        // Subagents run auto-approved under the intersected policy; Phase 9
        // adds real approvals.
        Ok(ApprovalDecision::Allow)
    }

    async fn checkpoint(&self, _st: &LoopState) -> Result<(), HarnessError> {
        // Plain service: no K/V state — the invocation journal IS the durable
        // record. Bounded by `max_turns`, so no segmentation is needed.
        Ok(())
    }

    async fn drain_inbox(&self, _st: &mut LoopState) -> Result<(), HarnessError> {
        Ok(())
    }

    fn emit(&self, ev: the_loop_types::AgentEvent) {
        tracing::debug!(?ev, "subagent event (not persisted)");
    }

    fn now(&self) -> DateTime<Utc> {
        self.now
    }

    fn uuid(&self) -> Uuid {
        let counter = self.uuid_counter.fetch_add(1, Ordering::SeqCst);
        Uuid::from_u128((u128::from(self.uuid_seed) << 64) | u128::from(counter))
    }

    fn should_yield(&self, _st: &LoopState) -> bool {
        // Bounded runs (max_turns ≤ agent cap) — never segment (plan §Worker).
        false
    }

    fn sandbox_backend(&self) -> &Arc<dyn SandboxBackend> {
        &self.app.sandbox
    }

    fn attach_sandbox(&self, handle: SandboxHandle) {
        *self.handle.lock().expect("sandbox lock poisoned") = Some(handle);
    }

    fn tool_context(
        &self,
        st: &LoopState,
        skills: &Arc<the_loop_harness::SkillsIndex>,
    ) -> Result<ToolContext, HarnessError> {
        let handle = self
            .handle
            .lock()
            .expect("sandbox lock poisoned")
            .clone()
            .ok_or_else(|| {
                HarnessError::Tool(
                    "sandbox not attached — handoff missing parent sandbox".to_string(),
                )
            })?;
        Ok(ToolContext {
            session_id: st.session_id.clone(),
            agent_id: st.agent_id.clone(),
            sandbox: handle,
            sandbox_backend: self.app.sandbox.clone(),
            artifacts: self.app.artifacts.clone(),
            file_reads: st.file_reads.clone(),
            todos: the_loop_harness::TodosCell::default(),
            skills: skills.clone(),
        })
    }
}
