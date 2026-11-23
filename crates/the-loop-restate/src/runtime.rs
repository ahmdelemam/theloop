//! `RestateRuntime`: the durable [`AgentRuntime`] (spec §7 — one loop, two
//! runtimes). Every side effect goes through a **named** `ctx.run` step with
//! an explicit retry policy and is immediately awaited (phase-03 ctx.run
//! rules); time and UUIDs come from journaled sources, never wall-clock
//! randomness (spec §8).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use restate_sdk::prelude::{
    ContextClient, ContextReadState, ContextSideEffects, ContextTimers, Json, ObjectContext,
    RunFuture, RunRetryPolicy,
};
use the_loop_harness::{
    AgentRuntime, ApprovalDecision, ApprovalRequest, HarnessError, LoopState, QueryLoop,
    SubagentHandoff, SubagentReport, TodosCell, Tool, ToolContext, ToolResult, ToolUse,
};
use the_loop_llm::{LlmError, LlmErrorKind, ModelRequest};
use the_loop_sandbox::{SandboxBackend, SandboxError, SandboxHandle};
use the_loop_types::{
    AgentEvent, ApprovalResolution, EventRing, LoopStateHeader, ModelResponse, PendingApprovalWire,
    SandboxHandleWire, TaskStatus,
};
use uuid::Uuid;

use crate::app::AppState;
use crate::store::checkpoint_state;

/// Deterministic UUIDs: journaled random seed + invocation-local counter —
/// never `Uuid::new_v4()` in handler paths (spec §8).
pub struct RestateRuntime<'a, 'ctx> {
    ctx: &'a ObjectContext<'ctx>,
    app: Arc<AppState>,
    loop_: Arc<QueryLoop>,
    /// Turns checkpointed in this invocation (segment boundary, spec §9.2).
    turns_this_invocation: AtomicU32,
    /// `st.messages.len()` after the last checkpoint — appended-slice window.
    watermark: Mutex<usize>,
    /// Session sandbox (created in `submit`, attached from the header on load).
    handle: Mutex<Option<SandboxHandle>>,
    /// Events emitted since the last checkpoint.
    pending_events: Mutex<Vec<AgentEvent>>,
    /// Persisted ring loaded at invocation start; re-written at checkpoints.
    ring: Mutex<EventRing>,
    /// Journaled clock — cached once per invocation (`time.init` step).
    now: DateTime<Utc>,
    /// Journaled random seed (`ctx.random_seed`) + counter → deterministic UUIDs.
    uuid_seed: u64,
    uuid_counter: AtomicU64,
    /// Tool names granted by an "always allow" approval in this invocation.
    session_allow: Mutex<BTreeSet<String>>,
    remember_next: Mutex<bool>,
}

impl<'a, 'ctx> RestateRuntime<'a, 'ctx> {
    /// Build the runtime for one invocation: journals the clock, loads the
    /// events ring, and initializes the message watermark.
    pub async fn new(
        ctx: &'a ObjectContext<'ctx>,
        app: Arc<AppState>,
        loop_: Arc<QueryLoop>,
        watermark: usize,
    ) -> Result<Self, restate_sdk::prelude::HandlerError> {
        // Journaled time — deterministic under replay, `Utc::now()` never runs
        // in a replayed path. Millis (i64) satisfy the Restate serde bounds.
        let now_millis: i64 = ctx
            .run(|| async {
                Ok::<_, restate_sdk::prelude::HandlerError>(chrono::Utc::now().timestamp_millis())
            })
            .name("time.init")
            .await?;
        let now = DateTime::<Utc>::from_timestamp_millis(now_millis).unwrap_or_default();
        let ring: Option<EventRing> = ctx
            .get::<Json<EventRing>>("events")
            .await?
            .map(|j| j.into_inner());
        let allowed: BTreeSet<String> = ctx
            .get::<Json<LoopStateHeader>>("loop_state")
            .await?
            .map(|j| j.into_inner().session_allow.into_iter().collect())
            .unwrap_or_default();
        Ok(Self {
            ctx,
            app,
            loop_,
            turns_this_invocation: AtomicU32::new(0),
            watermark: Mutex::new(watermark),
            handle: Mutex::new(None),
            pending_events: Mutex::new(Vec::new()),
            ring: Mutex::new(ring.unwrap_or_default()),
            now,
            uuid_seed: ctx.random_seed(),
            uuid_counter: AtomicU64::new(0),
            session_allow: Mutex::new(allowed),
            remember_next: Mutex::new(false),
        })
    }

    /// Take the sandbox handle out (terminal settle: destroy once, journaled).
    pub fn take_sandbox(&self) -> Option<SandboxHandle> {
        self.handle.lock().expect("sandbox lock poisoned").take()
    }

    /// The loop this invocation drives (agent profile, limits, tools).
    pub fn loop_(&self) -> &Arc<QueryLoop> {
        &self.loop_
    }

    /// The attached session sandbox (cloned; None before attach).
    pub fn sandbox(&self) -> Option<SandboxHandle> {
        self.handle.lock().expect("sandbox lock poisoned").clone()
    }

    /// Set the checkpoint watermark after loading persisted messages, so the
    /// next checkpoint only writes messages appended in THIS invocation.
    pub fn set_watermark(&self, watermark: usize) {
        *self.watermark.lock().expect("watermark lock poisoned") = watermark;
    }
}

/// Classify an LLM error for the `ctx.run` closure: only transient kinds are
/// retryable; everything else becomes a `TerminalError` (no retries).
pub(crate) fn llm_to_handler(e: LlmError) -> restate_sdk::prelude::HandlerError {
    match e.kind {
        LlmErrorKind::Auth
        | LlmErrorKind::BadRequest
        | LlmErrorKind::Unsupported
        | LlmErrorKind::Config
        | LlmErrorKind::Refusal => restate_sdk::prelude::TerminalError::new(e.to_string()).into(),
        _ => restate_sdk::prelude::HandlerError::from(e),
    }
}

/// The SDK resolves in-flight durable futures with a 409 `cancelled`
/// terminal error when Restate cancels the invocation (phase-04 plan
/// §cancel propagation).
pub(crate) fn terminal_is_cancelled(e: &restate_sdk::prelude::TerminalError) -> bool {
    e.code() == 409 && e.message() == "cancelled"
}

impl AgentRuntime for RestateRuntime<'_, '_> {
    async fn llm(&self, step: &str, req: ModelRequest) -> Result<ModelResponse, HarnessError> {
        let provider = self
            .app
            .llm_for(&self.loop_.agent.model_provider)
            .map_err(|e| HarnessError::Config(e.to_string()))?;
        let retry: RunRetryPolicy = self.app.llm_retry.clone();
        let price = self.loop_.agent.price;
        let provider_name = self.loop_.agent.model_provider.clone();
        let step_name = step.to_string();
        let result: Result<Json<ModelResponse>, restate_sdk::prelude::TerminalError> = self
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
        let retry: RunRetryPolicy = self.app.tool_retry.clone();
        // Logical outcomes (success, timeout, schema, recovery) are `Ok`
        // tool results; only `ToolError::Infra`/sandbox infrastructure errors
        // bubble up as retryable errors (spec §7 retry table).
        let result: Result<Json<ToolResult>, restate_sdk::prelude::TerminalError> = self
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
                            Ok(Err(the_loop_harness::ToolError::Infra(msg))) => Err(
                                restate_sdk::prelude::HandlerError::from(SandboxError::Other(msg)),
                            ),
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
        handoff: SubagentHandoff,
    ) -> Result<SubagentReport, HarnessError> {
        self.emit(AgentEvent::SubagentStarted {
            subagent_id: handoff.subagent_id.clone(),
            agent_type: handoff.agent_type.clone(),
        });
        // Durable RPC: the Worker service call runs in the HANDLER context —
        // never inside a `ctx.run` closure (spec §5.1, phase-04 plan). The
        // journal records the call; replay reuses its result instead of
        // re-spawning (integration-tested in `subagents.rs`).
        let result: Result<Json<SubagentReport>, restate_sdk::prelude::TerminalError> = self
            .ctx
            .service_client::<crate::worker::WorkerClient>()
            .execute(Json(handoff.clone()))
            .call()
            .await;
        match result {
            Ok(Json(report)) => {
                self.emit(AgentEvent::SubagentFinished {
                    subagent_id: report.subagent_id.clone(),
                    status: report.status,
                });
                Ok(report)
            }
            Err(e) => {
                let text = e.to_string();
                if text.contains("cancelled") {
                    Err(HarnessError::Cancelled)
                } else {
                    Err(HarnessError::Tool(format!(
                        "subagent invocation failed: {text}"
                    )))
                }
            }
        }
    }

    fn remember_allow(&self, tool: &str) {
        self.session_allow
            .lock()
            .expect("session allow lock poisoned")
            .insert(tool.to_string());
    }

    fn session_allows(&self, tool: &str) -> bool {
        self.session_allow
            .lock()
            .expect("session allow lock poisoned")
            .contains(tool)
    }

    fn take_remember(&self) -> bool {
        let mut flag = self.remember_next.lock().expect("remember lock poisoned");
        let value = *flag;
        *flag = false;
        value
    }

    async fn await_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, HarnessError> {
        use crate::store::StateKv;
        use restate_sdk::prelude::ContextAwakeables;
        the_loop_harness::global_metrics().approval_pending();
        let (id, promise) = self.ctx.awakeable::<Json<ApprovalResolution>>();
        let mut header: LoopStateHeader = self
            .ctx
            .get_state("loop_state")
            .await
            .map_err(HarnessError::Config)?
            .unwrap_or_default();
        header.status = TaskStatus::AwaitingApproval;
        header.pending_approval = Some(PendingApprovalWire {
            awakeable_id: id.clone(),
            action: req.action.clone(),
            risk: req.risk,
            details: req.prompt.clone(),
            requested_at: Some(self.now),
        });
        self.ctx.set_state("loop_state", header.clone());
        let action = req.action.clone();
        let session_id = self.ctx.key().to_string();
        let _: Json<()> = self
            .ctx
            .run(move || async move {
                tracing::warn!(
                    session_id = %session_id,
                    action = %action,
                    "APPROVAL REQUIRED — the-loop approve <session> --yes|--no"
                );
                Ok::<_, restate_sdk::prelude::HandlerError>(Json(()))
            })
            .name(format!("approval.notify.{id}"))
            .await
            .map_err(|e| HarnessError::Config(e.to_string()))?;

        let timeout = self
            .ctx
            .sleep(Duration::from_secs(self.app.limits.approval_timeout_secs));
        let resolution = restate_sdk::select! {
            Ok(Json(res)) = promise => res,
            _ = timeout => ApprovalResolution {
                allow: false,
                by: "system".into(),
                reason: "approval timeout".into(),
                remember: false,
            },
            else => ApprovalResolution {
                allow: false,
                by: "system".into(),
                reason: "approval failed".into(),
                remember: false,
            },
            on_cancel => {
                the_loop_harness::global_metrics().approval_settled();
                return Err(HarnessError::Cancelled);
            }
        };
        header.status = TaskStatus::Running;
        header.pending_approval = None;
        self.ctx.set_state("loop_state", header);
        the_loop_harness::global_metrics().approval_settled();
        if resolution.remember {
            *self.remember_next.lock().expect("remember lock poisoned") = true;
        }
        if resolution.allow {
            Ok(ApprovalDecision::Allow)
        } else {
            Ok(ApprovalDecision::Deny(format!(
                "rejected by {}: {}",
                resolution.by, resolution.reason
            )))
        }
    }

    async fn checkpoint(&self, st: &LoopState) -> Result<(), HarnessError> {
        let cost_usd = self.loop_.agent.price.cost_usd(
            st.usage.input_tokens,
            st.usage.cached_input_tokens,
            st.usage.output_tokens,
        );
        let handle: Option<SandboxHandleWire> = self
            .handle
            .lock()
            .expect("sandbox lock poisoned")
            .as_ref()
            .cloned()
            .map(Into::into);
        let pending = {
            let mut p = self.pending_events.lock().expect("events lock poisoned");
            std::mem::take(&mut *p)
        };
        let mut watermark = self.watermark.lock().expect("watermark lock poisoned");
        let mut ring = self.ring.lock().expect("ring lock poisoned");
        if *watermark > st.messages.len() {
            *watermark = 0;
        }
        let wrote_messages = !st.messages[*watermark..].is_empty();
        checkpoint_state(
            self.ctx,
            st,
            &mut watermark,
            pending,
            &mut ring,
            handle,
            cost_usd,
        );
        drop(ring);
        drop(watermark);
        if wrote_messages {
            // A real turn boundary — the early `Running` checkpoint (no new
            // messages) must not count toward turns_per_invocation.
            self.turns_this_invocation.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn drain_inbox(&self, _st: &mut LoopState) -> Result<(), HarnessError> {
        // Phase 9.3: separate SessionInbox object (no lock conflict with the
        // running exclusive handler). No-op until then.
        Ok(())
    }

    fn emit(&self, ev: AgentEvent) {
        self.pending_events
            .lock()
            .expect("events lock poisoned")
            .push(ev);
    }

    fn now(&self) -> DateTime<Utc> {
        self.now
    }

    fn uuid(&self) -> Uuid {
        let counter = self.uuid_counter.fetch_add(1, Ordering::SeqCst);
        Uuid::from_u128((u128::from(self.uuid_seed) << 64) | u128::from(counter))
    }

    fn should_yield(&self, _st: &LoopState) -> bool {
        self.turns_this_invocation.load(Ordering::SeqCst) >= self.loop_.limits.turns_per_invocation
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
                HarnessError::Tool("sandbox not attached — session not initialized".to_string())
            })?;
        Ok(ToolContext {
            session_id: st.session_id.clone(),
            agent_id: st.agent_id.clone(),
            sandbox: handle,
            sandbox_backend: self.app.sandbox.clone(),
            artifacts: self.app.artifacts.clone(),
            file_reads: st.file_reads.clone(),
            todos: TodosCell::default(),
            skills: skills.clone(),
        })
    }
}
