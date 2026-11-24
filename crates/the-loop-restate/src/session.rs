//! `Session` — the Restate Virtual Object (phase-03 plan, spec §9).
//!
//! One session per task (`session_id` = object key). Exclusive handlers
//! (`submit`, `resume`) write K/V state and drive the ONE `QueryLoop`; shared
//! handlers (`status`, `events`) are read-only and never block `submit`.
//!
//! Segmentation (spec §9.2): after `turns_per_invocation` the handler
//! checkpoints and sends a **one-way** `resume` to itself — never an awaited
//! self-call, which would deadlock the Virtual Object.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use restate_sdk::prelude::*;
use serde::Deserialize;
use the_loop_harness::{AgentRuntime, HarnessError, LoopState, QueryLoop, RunOutcome};
use the_loop_sandbox::{SandboxCreateOptions, SandboxHandle};
use the_loop_types::{
    AgentEvent, EventRing, LoopStateHeader, Message, PendingApprovalWire, RunOverrides,
    SessionMode, StatusResponse, TaskBudget, TaskStatus, TurnSummary, UserMessage,
};

use crate::app::AppState;
use crate::error::harness_to_handler;
use crate::orchestrate::run_orchestrated;
use crate::runtime::RestateRuntime;
use crate::store::load_state;

/// The Session Virtual Object. `SessionImpl` is a plan-name alias.
pub struct Session(pub Arc<AppState>);

/// Alias kept for the phase-03 plan naming (`SessionImpl.serve()`).
pub type SessionImpl = Session;

#[object]
impl Session {
    /// First goal AND follow-ups: append the user message, drive the loop
    /// until done or a segment yield. Idempotency lives on the ingress
    /// `/send` idempotency key (spec §9.4).
    #[handler]
    async fn submit(
        &self,
        ctx: ObjectContext<'_>,
        Json(msg): Json<UserMessage>,
    ) -> Result<Json<TurnSummary>, HandlerError> {
        let app = self.0.clone();
        let session_id = ctx.key().to_string();
        app.record_invocation(ctx.invocation_id());
        let admitted: Json<bool> = ctx
            .run({
                let app = app.clone();
                let session_id = session_id.clone();
                move || {
                    let app = app.clone();
                    let session_id = session_id.clone();
                    async move { Ok::<_, HandlerError>(Json(app.try_admit(&session_id))) }
                }
            })
            .name("guardrail.admit")
            .await?;
        if !admitted.into_inner() {
            return Err(TerminalError::new(format!(
                "max concurrent sessions ({})",
                app.limits.max_concurrent_sessions
            ))
            .into());
        }
        let mut slot = SessionSlot {
            app: app.clone(),
            id: session_id.clone(),
            release: true,
        };

        let mode = msg.mode.unwrap_or(SessionMode::Direct);
        let agent_name = msg.agent.clone().unwrap_or_else(|| "main".to_string());
        let overrides: Option<RunOverrides> = msg.overrides.clone();
        // Task budget: the persisted one wins (it is a cumulative ceiling for
        // the whole session); a first submit adopts the caller's budget.
        let budget = resolve_budget(stored_budget(&ctx).await?, msg.budget);
        if let Some(b) = &budget {
            b.validate().map_err(TerminalError::new)?;
        }
        // Resolve the loop BEFORE loading state so the header (which records
        // the alias) drives later segments deterministically.
        let loop_ = budgeted(
            app.loop_for(
                &agent_name,
                overrides.as_ref().and_then(|o| o.model_alias.as_deref()),
                overrides.as_ref().and_then(|o| o.max_turns),
            )
            .await
            .map_err(TerminalError::new)?,
            budget.as_ref(),
        );

        let rt = RestateRuntime::new(&ctx, app.clone(), loop_.clone(), 0).await?;
        let (mut st, header) = load_state(&ctx, &session_id, &agent_name, rt.now())
            .await
            .map_err(TerminalError::new)?;
        // Messages loaded from K/V are already persisted — resume the
        // checkpoint watermark after them.
        rt.set_watermark(st.messages.len());
        // Durable: the first checkpoint writes it into the header, later
        // segments and follow-ups re-read it.
        st.budget = budget;

        let is_new = header.started_at.is_none();
        if is_new {
            st.agent_id = agent_name.clone();
            st.model_alias = Some(loop_.agent.model_alias.clone());
            // Sandbox create — journaled, get-or-create, deterministic name
            // (spec §8). Handle persisted in the header at the first
            // checkpoint and reused by later segments.
            let handle = ensure_sandbox(&ctx, app.clone(), &loop_, &st).await?;
            rt.attach_sandbox(handle);
            // start_session minus the sandbox create (which must be a
            // journaled step — see above).
            st.system_prompt = loop_.agent.system_prompt.clone();
            st.started_at = rt.now();
            st.status = TaskStatus::Running;
            loop_
                .hooks
                .on_session_start(&st)
                .await
                .map_err(harness_to_handler)?;
        } else {
            // Existing session. If the previous run settled (terminal), its
            // sandbox was destroyed — get-or-create again (same deterministic
            // name; the workspace survives). Mid-run (yielded segment) the
            // sandbox is alive: re-attach the persisted handle.
            if st.status == TaskStatus::Running {
                if let Some(handle) = header.sandbox.clone() {
                    rt.attach_sandbox(handle.into());
                }
            } else {
                // New run on an existing session: bump the turn so this run's
                // messages land in fresh per-turn keys (the previous run's
                // final key is never rewritten).
                st.turn += 1;
                let handle = ensure_sandbox(&ctx, app.clone(), &loop_, &st).await?;
                rt.attach_sandbox(handle);
            }
            st.status = TaskStatus::Running;
            st.final_answer = None;
            st.error = None;
        }

        // Persist `Running` + the sandbox handle up front so `status` shows
        // the run in-flight (and a crash here replays with the handle saved).
        rt.checkpoint(&st).await.map_err(harness_to_handler)?;

        loop_
            .submit_user(&rt, &mut st, Message::user(msg.text.clone()))
            .await
            .map_err(harness_to_handler)?;

        let settled = if mode == SessionMode::Orchestrated {
            // Orchestrated from the start (phase-05 plan §mode routing): the
            // goal goes straight to the Planner — no main-loop drive, no
            // direct-mode LLM turns.
            let goal = msg.text.clone();
            run_orchestrated(&ctx, &app, &mut st, &rt, goal).await?;
            settle_terminal(&ctx, app.clone(), &rt, &mut st).await
        } else {
            // Direct mode (the DEFAULT — no Planner call): drive the ONE loop.
            let outcome = loop_
                .drive(&rt, &mut st)
                .await
                .map_err(harness_to_handler)?;
            if matches!(outcome, RunOutcome::Done(_)) && st.orchestrate {
                // The main agent escalated via `escalate_to_plan`: continue with
                // the orchestrated pipeline for the original goal on the SAME
                // sandbox (before any terminal teardown).
                let goal = first_user_goal(&st);
                run_orchestrated(&ctx, &app, &mut st, &rt, goal).await?;
                settle_terminal(&ctx, app.clone(), &rt, &mut st).await
            } else {
                settle_outcome(&ctx, app.clone(), &loop_, &mut st, &rt, outcome).await
            }
        };
        // A yielded segment stays Running and keeps its slot. Terminal
        // runs release it (also released from sandbox teardown).
        if st.status == TaskStatus::Running {
            slot.release = false;
        }
        settled
    }

    /// Self-invoked continuation after a segment yield (one-way send).
    /// No-op when the session is not mid-run (idempotent).
    #[handler]
    async fn resume(&self, ctx: ObjectContext<'_>) -> Result<Json<TurnSummary>, HandlerError> {
        let app = self.0.clone();
        let session_id = ctx.key().to_string();
        app.record_invocation(ctx.invocation_id());

        let loop_ = loop_by_header(&app, &ctx).await?;
        let rt = RestateRuntime::new(&ctx, app.clone(), loop_, 0).await?;
        let (mut st, header) = load_state(&ctx, &session_id, "main", rt.now())
            .await
            .map_err(TerminalError::new)?;
        rt.set_watermark(st.messages.len());

        if st.status != TaskStatus::Running {
            // Idempotent no-op: segment already settled (e.g. a follow-up
            // submit drained the queue first).
            return Ok(Json(summarize(
                &st,
                cost_of(&rt, &st),
                ctx.invocation_id().to_string(),
            )));
        }
        if let Some(handle) = header.sandbox.clone() {
            rt.attach_sandbox(handle.into());
        }
        let loop_ = rt.loop_().clone();
        drive_and_settle(&ctx, app.clone(), &loop_, &mut st, &rt).await
    }

    /// Resolve the pending awakeable. Shared handlers cannot write state;
    /// `submit` clears `pending_approval` when it resumes.
    #[handler]
    async fn approve(
        &self,
        ctx: SharedObjectContext<'_>,
        Json(req): Json<ApproveRequest>,
    ) -> Result<(), HandlerError> {
        let header: LoopStateHeader = ctx
            .get::<Json<LoopStateHeader>>("loop_state")
            .await?
            .map(|j| j.into_inner())
            .unwrap_or_default();
        let id = approve_target(
            header.pending_approval.as_ref(),
            req.awakeable_id.as_deref(),
        )
        .map_err(TerminalError::new)?;
        ctx.resolve_awakeable(
            &id,
            Json(the_loop_types::ApprovalResolution {
                allow: req.allow,
                by: req.by,
                reason: req.reason,
                remember: req.remember,
            }),
        );
        Ok(())
    }

    /// Read-only progress poll — never blocks `submit` (shared handler).
    #[handler]
    async fn status(
        &self,
        ctx: SharedObjectContext<'_>,
    ) -> Result<Json<StatusResponse>, HandlerError> {
        let header: LoopStateHeader = ctx
            .get::<Json<LoopStateHeader>>("loop_state")
            .await?
            .map(|j| j.into_inner())
            .unwrap_or_default();
        Ok(Json(StatusResponse::from_header(ctx.key(), &header)))
    }

    /// Read-only event tail: every event with `seq > since` (spec §10).
    #[handler]
    async fn events(
        &self,
        ctx: SharedObjectContext<'_>,
        since: u64,
    ) -> Result<Json<Vec<AgentEvent>>, HandlerError> {
        let ring: EventRing = ctx
            .get::<Json<EventRing>>("events")
            .await?
            .map(|j| j.into_inner())
            .unwrap_or_default();
        Ok(Json(ring.since(since)))
    }
}

/// The loop for this session, per the header's agent + alias (resume path).
async fn loop_by_header(
    app: &Arc<AppState>,
    ctx: &ObjectContext<'_>,
) -> Result<Arc<QueryLoop>, HandlerError> {
    let header: LoopStateHeader = ctx
        .get::<Json<LoopStateHeader>>("loop_state")
        .await?
        .map(|j| j.into_inner())
        .unwrap_or_default();
    let agent = header
        .agent_id
        .clone()
        .unwrap_or_else(|| "main".to_string());
    let loop_ = app
        .loop_for(&agent, header.model_alias.as_deref(), None)
        .await
        .map_err(|e| HandlerError::from(TerminalError::new(e)))?;
    Ok(budgeted(loop_, header.budget.as_ref()))
}

/// The budget this session already adopted (`None` before the first
/// checkpoint). Follow-ups inherit it — they never replace it.
async fn stored_budget(ctx: &ObjectContext<'_>) -> Result<Option<TaskBudget>, HandlerError> {
    let header: LoopStateHeader = ctx
        .get::<Json<LoopStateHeader>>("loop_state")
        .await?
        .map(|j| j.into_inner())
        .unwrap_or_default();
    Ok(header.budget)
}

/// Resolve this submit's budget: the persisted one wins, otherwise the
/// caller's (first submit). Empty budgets normalize to `None`.
fn resolve_budget(stored: Option<TaskBudget>, incoming: Option<TaskBudget>) -> Option<TaskBudget> {
    let budget = stored.filter(|b| !b.is_empty()).or(incoming);
    budget.filter(|b| !b.is_empty())
}

/// Apply a budget to a cached loop without mutating it: the cache is shared
/// by every session of the same agent/alias/turn-cap.
fn budgeted(loop_: Arc<QueryLoop>, budget: Option<&TaskBudget>) -> Arc<QueryLoop> {
    match budget {
        Some(b) => Arc::new(loop_.with_budget(b)),
        None => loop_,
    }
}

/// Journaled, get-or-create sandbox (spec §8): deterministic name comes from
/// the backend; the same step returns the same handle on replay.
async fn ensure_sandbox(
    ctx: &ObjectContext<'_>,
    app: Arc<AppState>,
    loop_: &QueryLoop,
    st: &LoopState,
) -> Result<SandboxHandle, HandlerError> {
    let opts = SandboxCreateOptions {
        session_id: st.session_id.clone(),
        agent_id: Some(st.agent_id.clone()),
        image: loop_.sandbox.image.clone(),
        workspace_mount: loop_.sandbox.workspace_mount.clone(),
        env: BTreeMap::new(),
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
        .name("sandbox.create")
        .retry_policy(retry)
        .await?;
    Ok(handle.into_inner())
}

/// Journaled, idempotent sandbox teardown on terminal settle (spec §8).
async fn destroy_sandbox(
    ctx: &ObjectContext<'_>,
    app: Arc<AppState>,
    rt: &RestateRuntime<'_, '_>,
) -> Result<(), HandlerError> {
    app.release_session(ctx.key());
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
        .name("sandbox.destroy")
        .retry_policy(retry)
        .await?;
    Ok(())
}

/// The original user goal of the session (escalation path: the orchestrated
/// pipeline re-runs the FIRST user message).
fn first_user_goal(st: &LoopState) -> String {
    st.messages
        .iter()
        .find(|m| m.role == the_loop_types::Role::User)
        .and_then(|m| m.text())
        .unwrap_or_default()
        .to_string()
}

/// Drive the ONE loop and settle (direct mode): terminal outcomes bump the
/// turn (fresh per-turn key), persist status/answer/error, destroy the
/// sandbox and checkpoint; a segment yield sends the one-way `resume`
/// self-send.
async fn drive_and_settle(
    ctx: &ObjectContext<'_>,
    app: Arc<AppState>,
    loop_: &Arc<QueryLoop>,
    st: &mut LoopState,
    rt: &RestateRuntime<'_, '_>,
) -> Result<Json<TurnSummary>, HandlerError> {
    let drive = loop_.drive(rt, st).await;
    let cancelled = matches!(drive, Err(HarnessError::Cancelled));
    let outcome = match drive {
        Ok(outcome) => outcome,
        Err(HarnessError::Cancelled) => RunOutcome::Cancelled,
        Err(e) => return Err(harness_to_handler(e)),
    };
    let summary = settle_outcome(ctx, app, loop_, st, rt, outcome).await?;
    if cancelled {
        // Compensation (checkpoint + sandbox teardown) already ran. End the
        // invocation as cancelled so Restate does not retry it.
        return Err(harness_to_handler(HarnessError::Cancelled));
    }
    Ok(summary)
}

/// Settle a finished direct-mode drive (phase-03 semantics).
async fn settle_outcome(
    ctx: &ObjectContext<'_>,
    app: Arc<AppState>,
    _loop_: &Arc<QueryLoop>,
    st: &mut LoopState,
    rt: &RestateRuntime<'_, '_>,
    outcome: RunOutcome,
) -> Result<Json<TurnSummary>, HandlerError> {
    match outcome {
        RunOutcome::Yielded => {
            // Already checkpointed by `drive`; continue in a NEW invocation
            // so the journal stays bounded and the object lock is released
            // for queued user messages (spec §9.2). One-way — never awaited.
            ctx.object_client::<SessionClient>(ctx.key())
                .resume()
                .send();
            Ok(Json(summarize(
                st,
                cost_of(rt, st),
                ctx.invocation_id().to_string(),
            )))
        }
        RunOutcome::Done(answer) => {
            st.turn += 1; // fresh per-turn key for the final checkpoint
            st.final_answer = Some(answer.text);
            // Checkpoint first (records the sandbox handle in the header),
            // then destroy — replay-safe order, journaled steps.
            rt.checkpoint(st).await.map_err(harness_to_handler)?;
            destroy_sandbox(ctx, app, rt).await?;
            Ok(Json(summarize(
                st,
                cost_of(rt, st),
                ctx.invocation_id().to_string(),
            )))
        }
        RunOutcome::Incomplete(wrap) => {
            st.turn += 1;
            st.final_answer = Some(wrap.summary);
            rt.checkpoint(st).await.map_err(harness_to_handler)?;
            destroy_sandbox(ctx, app, rt).await?;
            Ok(Json(summarize(
                st,
                cost_of(rt, st),
                ctx.invocation_id().to_string(),
            )))
        }
        RunOutcome::Failed(reason) => {
            st.turn += 1;
            st.status = TaskStatus::Failed;
            st.error = Some(reason);
            rt.checkpoint(st).await.map_err(harness_to_handler)?;
            destroy_sandbox(ctx, app, rt).await?;
            Ok(Json(summarize(
                st,
                cost_of(rt, st),
                ctx.invocation_id().to_string(),
            )))
        }
        RunOutcome::Cancelled => {
            st.turn += 1;
            st.status = TaskStatus::Cancelled;
            rt.checkpoint(st).await.map_err(harness_to_handler)?;
            destroy_sandbox(ctx, app, rt).await?;
            Ok(Json(summarize(
                st,
                cost_of(rt, st),
                ctx.invocation_id().to_string(),
            )))
        }
    }
}

/// Settle a run whose terminal status was already set (orchestrated path —
/// `run_orchestrated` writes `Done`/`Failed` + answer/error): bump the turn,
/// checkpoint, destroy the sandbox, summarize.
async fn settle_terminal(
    ctx: &ObjectContext<'_>,
    app: Arc<AppState>,
    rt: &RestateRuntime<'_, '_>,
    st: &mut LoopState,
) -> Result<Json<TurnSummary>, HandlerError> {
    st.turn += 1; // fresh per-turn key for the final checkpoint
    rt.checkpoint(st).await.map_err(harness_to_handler)?;
    destroy_sandbox(ctx, app, rt).await?;
    Ok(Json(summarize(
        st,
        cost_of(rt, st),
        ctx.invocation_id().to_string(),
    )))
}

fn cost_of(rt: &RestateRuntime<'_, '_>, st: &LoopState) -> f64 {
    rt.loop_().agent.price.cost_usd(
        st.usage.input_tokens,
        st.usage.cached_input_tokens,
        st.usage.output_tokens,
    )
}

fn summarize(st: &LoopState, cost_usd: f64, invocation_id: String) -> TurnSummary {
    TurnSummary {
        session_id: st.session_id.clone(),
        status: st.status,
        turn: st.turn,
        final_answer: st.final_answer.clone(),
        error: st.error.clone(),
        cost_usd,
        usage: st.usage,
        invocation_id,
    }
}

#[derive(Debug, Deserialize)]
struct ApproveRequest {
    #[serde(default)]
    awakeable_id: Option<String>,
    allow: bool,
    #[serde(default)]
    by: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    remember: bool,
}

/// The awakeable id the shared handler may resolve. It does not write state.
pub fn approve_target(
    pending: Option<&PendingApprovalWire>,
    requested_id: Option<&str>,
) -> Result<String, String> {
    let pending = pending.ok_or_else(|| "no pending approval".to_string())?;
    if let Some(id) = requested_id {
        if id != pending.awakeable_id {
            return Err("awakeable id mismatch".into());
        }
    }
    Ok(pending.awakeable_id.clone())
}

/// Releases the concurrency slot when `submit` returns, unless the run
/// yielded and must keep the slot for `resume`.
struct SessionSlot {
    app: Arc<AppState>,
    id: String,
    release: bool,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        if self.release {
            self.app.release_session(&self.id);
        }
    }
}

/// Public key Restate uses when it signs requests to this worker.
/// `RESTATE_IDENTITY_PUBLIC_KEY`, or the file written by
/// `deploy/scripts/restate-identity.sh`.
pub fn restate_identity_public_key() -> Result<String, String> {
    if let Ok(raw) = std::env::var("RESTATE_IDENTITY_PUBLIC_KEY") {
        if !raw.trim().is_empty() {
            return parse_identity_public_key(&raw);
        }
    }
    let path = std::env::var("RESTATE_IDENTITY_PUBLIC_KEY_FILE")
        .unwrap_or_else(|_| "artifacts/restate-identity/public-key".to_string());
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| format!("Restate request identity public key is required ({path})"))?;
    parse_identity_public_key(&raw)
}

pub fn parse_identity_public_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("Restate identity public key is empty".into());
    }
    Endpoint::builder()
        .identity_key(key)
        .map_err(|err| err.to_string())?;
    Ok(key.to_string())
}

fn endpoint(app: Arc<AppState>) -> Result<Endpoint, String> {
    let key = restate_identity_public_key()?;
    Ok(Endpoint::builder()
        .identity_key(&key)
        .map_err(|err| err.to_string())?
        .bind(Session(app.clone()))
        .bind(crate::worker::Worker(app.clone()))
        .bind(crate::planner::Planner(app.clone()))
        .bind(crate::judge::Judge(app))
        .build())
}

/// Bootstrap an HTTP server for the Session object AND the Worker/Planner/
/// Judge services on `addr` (CLI `serve`). One endpoint, one deployment —
/// Restate discovers every service from it. Unsigned requests are rejected.
pub async fn serve(app: Arc<AppState>, addr: SocketAddr) -> Result<(), String> {
    let endpoint = endpoint(app)?;
    HttpServer::new(endpoint).listen_and_serve(addr).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_loop_types::RiskLevel;

    #[test]
    fn resolve_budget_prefers_the_persisted_budget() {
        let persisted = TaskBudget {
            max_turns: Some(3),
            ..Default::default()
        };
        let incoming = TaskBudget {
            max_turns: Some(99),
            ..Default::default()
        };
        assert_eq!(
            resolve_budget(Some(persisted), Some(incoming)),
            Some(persisted)
        );
        assert_eq!(resolve_budget(Some(persisted), None), Some(persisted));
        assert_eq!(resolve_budget(None, Some(incoming)), Some(incoming));
        assert_eq!(resolve_budget(None, None), None);
        // An empty budget is the same as no budget.
        assert_eq!(resolve_budget(Some(TaskBudget::default()), None), None);
    }

    #[test]
    fn approve_handler_readonly() {
        assert!(approve_target(None, None).is_err());
        let pending = PendingApprovalWire {
            awakeable_id: "aw-1".into(),
            action: "shell".into(),
            risk: RiskLevel::Medium,
            details: String::new(),
            requested_at: None,
        };
        assert_eq!(approve_target(Some(&pending), None).unwrap(), "aw-1");
        assert!(approve_target(Some(&pending), Some("other")).is_err());
    }

    #[test]
    fn identity_public_key_must_parse() {
        assert!(parse_identity_public_key("").is_err());
        assert!(parse_identity_public_key("not-a-key").is_err());
        assert!(
            parse_identity_public_key("publickeyv1_ChjENKeMvCtRnqG2mrBK1HmPKufgFUc98K8B3ononQvp")
                .is_ok()
        );
    }
}
