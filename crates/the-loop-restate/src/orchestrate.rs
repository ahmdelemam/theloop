//! Orchestrated mode (phase-05 plan §Session flow): the durable pipeline
//! behind `--mode orchestrated` and `escalate_to_plan`.
//!
//! Flow per attempt: `Planner.plan` → execute steps in topological waves via
//! `Worker.execute` (phase 6: concurrent within a wave, capped) → synthesis
//! (journaled LLM) →
//! deterministic checks in the sandbox → `Judge.evaluate(evidence)`.
//!
//! Verification order (phase-05 plan): **deterministic checks FIRST, then
//! the Judge**. A failing check re-plans WITHOUT a judge LLM call; only a
//! green check run reaches the Judge. `JudgeVerdict::Revise` re-plans with
//! the feedback; after `max_judge_iterations` revisions (default 3) the run
//! fails (guardrail — hard rule 5).
//!
//! Service calls (`Planner`/`Worker`/`Judge`) run in the HANDLER context —
//! never inside a `ctx.run` closure; the synthesis and check steps are named
//! journaled `ctx.run` steps (spec §5.1, hard rule 3).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use restate_sdk::prelude::*;
use the_loop_harness::{
    AgentRuntime, MergeStatus, add_worktree, chunk_steps, commit_worktree, ensure_base_commit,
    merge_branch, repair_step, topological_waves, workspace_for,
};
use the_loop_llm::ModelRequest;
use the_loop_sandbox::{ExecSpec, SandboxHandle};
use the_loop_types::{
    ArtifactRef, Budget, CheckResult, JudgeRequest, JudgeVerdict, Message, ModelResponse,
    PlanRequest, PlanStep, SandboxHandleWire, SubagentHandoff, SubagentReport, TaskPlan,
    TaskStatus, Usage, WorkspaceMode,
};

use crate::app::AppState;
use crate::judge::JudgeClient;
use crate::planner::{PlannerClient, resolve_role_model};
use crate::runtime::{RestateRuntime, llm_to_handler};
use crate::store::StateKv;
use crate::worker::WorkerClient;

/// The session sandbox as wire data (worker handoffs, judge request).
/// `None` = no sandbox attached — a terminal configuration failure.
fn session_sandbox(rt: &RestateRuntime<'_, '_>) -> Result<SandboxHandleWire, HandlerError> {
    rt.sandbox()
        .map(Into::into)
        .ok_or_else(|| HandlerError::from(TerminalError::new("session sandbox not attached")))
}

/// Run the orchestrated pipeline for `goal` on the session's loop state.
/// Sets `st.status`/`st.final_answer`/`st.error`; the caller settles
/// (checkpoint, sandbox destroy, summary).
pub async fn run_orchestrated(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    st: &mut the_loop_harness::LoopState,
    rt: &RestateRuntime<'_, '_>,
    goal: String,
) -> Result<(), HandlerError> {
    let max_revisions = app.limits.max_judge_iterations.max(1);
    let mut revisions: u32 = 0;
    let mut context: Option<String> = None;

    loop {
        // 1. Plan (service call — the journal records it; replays reuse it).
        let plan: Json<TaskPlan> = ctx
            .service_client::<PlannerClient>()
            .plan(Json(PlanRequest {
                goal: goal.clone(),
                model: None,
                context: context.clone(),
            }))
            .call()
            .await?;
        let plan = plan.into_inner();

        // 2. Execute steps in dependency waves. A failed worker becomes a
        // failed report (siblings are kept) and that step is retried once.
        let results = execute_plan(ctx, app, st, rt, &goal, &context, &plan, revisions).await?;

        // 3. Synthesis (journaled LLM step).
        let (synthesis, synthesis_usage) = synthesize(ctx, app, &goal, &results).await?;
        st.usage.add(&synthesis_usage); // the synthesis draws from the session budget

        // 4. Deterministic checks — cheap and objective FIRST (phase-05
        // plan verification order). Pass/fail is not up to an LLM.
        let check_results = run_checks(ctx, app, rt, &plan.checks).await?;
        let failed: Vec<&CheckResult> = check_results.iter().filter(|c| c.exit_code != 0).collect();
        if !failed.is_empty() {
            // Revise WITHOUT a judge LLM call (hard rule 5).
            let feedback = format!(
                "Deterministic checks failed — fix the work before re-planning:\n{}",
                render_checks(&check_results)
            );
            if revisions >= max_revisions {
                st.status = TaskStatus::Failed;
                st.error = Some(format!(
                    "orchestrated run failed: deterministic checks still failing after \
                     {max_revisions} revisions\n\n{feedback}"
                ));
                return Ok(());
            }
            revisions += 1;
            context = Some(feedback);
            continue;
        }

        // 5. Judge (service call — evidence, not claims).
        let verdict: Json<JudgeVerdict> = ctx
            .service_client::<JudgeClient>()
            .evaluate(Json(JudgeRequest {
                goal: goal.clone(),
                success_criteria: plan.success_criteria.clone(),
                plan: plan.clone(),
                results: results.clone(),
                check_results: check_results.clone(),
                final_synthesis: Some(synthesis.clone()),
                sandbox: session_sandbox(rt)?,
                model: None,
            }))
            .call()
            .await?;
        match verdict.into_inner() {
            JudgeVerdict::Approve { summary } => {
                st.status = TaskStatus::Done;
                st.final_answer = Some(summary);
                return Ok(());
            }
            JudgeVerdict::Revise { feedback, .. } => {
                if revisions >= max_revisions {
                    st.status = TaskStatus::Failed;
                    st.error = Some(format!(
                        "orchestrated run failed: judge requested a {}{}th revision \
                         (max judge iterations: {max_revisions}); last feedback: {feedback}",
                        max_revisions + 1,
                        ordinal_suffix(max_revisions + 1)
                    ));
                    return Ok(());
                }
                revisions += 1;
                context = Some(feedback);
                continue;
            }
            JudgeVerdict::Reject { reason } => {
                st.status = TaskStatus::Failed;
                st.error = Some(format!("orchestrated run rejected by the judge: {reason}"));
                return Ok(());
            }
        }
    }
}

/// Host checkout for git worktrees. Docker sandboxes live in a volume
/// (`/workspace` is not a host directory), so they keep the shared checkout.
fn host_workspace(rt: &RestateRuntime<'_, '_>) -> Option<PathBuf> {
    let handle = rt.sandbox()?;
    let path = PathBuf::from(&handle.workspace);
    path.is_dir().then_some(path)
}

#[allow(clippy::too_many_arguments)]
fn step_handoff(
    app: &AppState,
    st: &the_loop_harness::LoopState,
    rt: &RestateRuntime<'_, '_>,
    goal: &str,
    context: &Option<String>,
    step: &PlanStep,
    mode: WorkspaceMode,
    workspace_path: Option<String>,
) -> Result<SubagentHandoff, HandlerError> {
    let budget = {
        let agents = app.agents.lock().expect("agents lock poisoned");
        if agents.definition(&step.agent_type).is_none() {
            return Err(
                TerminalError::new(format!("unknown agent type `{}`", step.agent_type)).into(),
            );
        }
        let cost_so_far = rt.loop_().agent.price.cost_usd(
            st.usage.input_tokens,
            st.usage.cached_input_tokens,
            st.usage.output_tokens,
        );
        Budget {
            turns: app.limits.max_turns.saturating_sub(st.turn),
            max_total_tokens: app
                .limits
                .max_total_tokens
                .saturating_sub(st.total_tokens()),
            max_cost_usd: (app.limits.max_cost_usd - cost_so_far).max(0.0),
        }
    };
    Ok(SubagentHandoff {
        parent_session_id: st.session_id.clone(),
        subagent_id: rt.uuid().to_string(),
        agent_type: step.agent_type.clone(),
        task: step.description.clone(),
        context_summary: format!(
            "Goal: {goal}\n\nPrior feedback:\n{}",
            context.as_deref().unwrap_or("(none)")
        ),
        artifacts: Vec::new(),
        depth: 1,
        budget_remaining: budget,
        parent_policy: rt.loop_().permissions.snapshot(),
        parent_sandbox: session_sandbox(rt)?,
        workspace: mode,
        workspace_path,
    })
}

async fn prepare_worktrees(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    attempt: u32,
    wave_idx: usize,
    workspace: PathBuf,
    wave: &[PlanStep],
) -> Result<BTreeMap<String, String>, HandlerError> {
    let writers: Vec<String> = wave
        .iter()
        .filter(|step| step.writes)
        .map(|step| step.id.clone())
        .collect();
    let retry = app.sandbox_retry.clone();
    let paths: Json<BTreeMap<String, String>> = ctx
        .run(move || {
            let workspace = workspace.clone();
            let writers = writers.clone();
            async move {
                ensure_base_commit(&workspace).map_err(|e| {
                    HandlerError::from(TerminalError::new(format!("git base commit: {e}")))
                })?;
                let mut paths = BTreeMap::new();
                for id in writers {
                    let path = add_worktree(&workspace, &id).map_err(|e| {
                        HandlerError::from(TerminalError::new(format!("git worktree `{id}`: {e}")))
                    })?;
                    paths.insert(id, path.display().to_string());
                }
                Ok(Json(paths))
            }
        })
        .name(format!("wave.{attempt}.{wave_idx}.worktrees"))
        .retry_policy(retry)
        .await?;
    Ok(paths.into_inner())
}

async fn merge_worktrees(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    attempt: u32,
    wave_idx: usize,
    workspace: PathBuf,
    worktrees: BTreeMap<String, String>,
    order: Vec<String>,
) -> Result<Option<String>, HandlerError> {
    let retry = app.sandbox_retry.clone();
    let conflict: Json<Option<String>> = ctx
        .run(move || {
            let workspace = workspace.clone();
            let worktrees = worktrees.clone();
            let order = order.clone();
            async move {
                for id in order {
                    if let Some(path) = worktrees.get(&id) {
                        commit_worktree(std::path::Path::new(path), &id).map_err(|e| {
                            HandlerError::from(TerminalError::new(format!(
                                "git commit `{id}`: {e}"
                            )))
                        })?;
                    }
                    match merge_branch(&workspace, &id).map_err(|e| {
                        HandlerError::from(TerminalError::new(format!("git merge `{id}`: {e}")))
                    })? {
                        MergeStatus::Clean => {}
                        MergeStatus::Conflict => return Ok(Json(Some(id))),
                    }
                }
                Ok(Json(None))
            }
        })
        .name(format!("wave.{attempt}.{wave_idx}.merge"))
        .retry_policy(retry)
        .await?;
    Ok(conflict.into_inner())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_chunk(
    ctx: &ObjectContext<'_>,
    app: &AppState,
    st: &the_loop_harness::LoopState,
    rt: &RestateRuntime<'_, '_>,
    goal: &str,
    context: &Option<String>,
    chunk: &[PlanStep],
    use_worktrees: bool,
    worktrees: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, SubagentReport>, HandlerError> {
    let mut handles = Vec::with_capacity(chunk.len());
    for step in chunk {
        let mode = workspace_for(step, use_worktrees);
        let workspace_path = worktrees.get(&step.id).cloned();
        let handoff = step_handoff(app, st, rt, goal, context, step, mode, workspace_path)?;
        let call = ctx
            .service_client::<WorkerClient>()
            .execute(Json(handoff))
            .call();
        handles.push((step.id.clone(), step.agent_type.clone(), call));
    }
    let mut results = BTreeMap::new();
    for (id, agent, call) in handles {
        let report = match call.await {
            Ok(Json(report)) => report,
            Err(err) => SubagentReport::failed(&id, &agent, err),
        };
        results.insert(id, report);
    }
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_wave(
    ctx: &ObjectContext<'_>,
    app: &AppState,
    st: &the_loop_harness::LoopState,
    rt: &RestateRuntime<'_, '_>,
    goal: &str,
    context: &Option<String>,
    wave: &[PlanStep],
    max_parallel: usize,
    use_worktrees: bool,
    worktrees: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, SubagentReport>, HandlerError> {
    let mut results = BTreeMap::new();
    for chunk in chunk_steps(wave, max_parallel) {
        results.extend(
            dispatch_chunk(
                ctx,
                app,
                st,
                rt,
                goal,
                context,
                &chunk,
                use_worktrees,
                worktrees,
            )
            .await?,
        );
    }
    let failed: Vec<PlanStep> = wave
        .iter()
        .filter(|step| {
            results
                .get(&step.id)
                .map(|report| report.status == the_loop_types::SubagentStatus::Failed)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    if !failed.is_empty() {
        for chunk in chunk_steps(&failed, max_parallel) {
            results.extend(
                dispatch_chunk(
                    ctx,
                    app,
                    st,
                    rt,
                    goal,
                    context,
                    &chunk,
                    use_worktrees,
                    worktrees,
                )
                .await?,
            );
        }
    }
    Ok(results)
}

async fn record_step(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    st: &mut the_loop_harness::LoopState,
    attempt: u32,
    wave_idx: usize,
    id: &str,
    report: SubagentReport,
) -> Result<(), HandlerError> {
    st.usage.add(&report.usage);
    ctx.set_state(&format!("step:{id}"), report.clone());
    let path = format!("reports/{id}.md");
    let body = report.summary.clone();
    let artifacts = app.artifacts.clone();
    let session = st.session_id.clone();
    let retry = app.tool_retry.clone();
    let path_for_run = path.clone();
    let _: Json<()> = ctx
        .run(move || {
            let artifacts = artifacts.clone();
            let session = session.clone();
            let path_for_run = path_for_run.clone();
            let body = body.clone();
            async move {
                artifacts
                    .write(&session, &path_for_run, body.as_bytes())
                    .map(|_| Json(()))
                    .map_err(|e| HandlerError::from(TerminalError::new(e.to_string())))
            }
        })
        .name(format!("artifact.report.{attempt}.{wave_idx}.{id}"))
        .retry_policy(retry)
        .await?;
    st.artifact_refs.push(ArtifactRef {
        path,
        description: format!("report {id}"),
    });
    ctx.set_state("artifacts", st.artifact_refs.clone());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_plan(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    st: &mut the_loop_harness::LoopState,
    rt: &RestateRuntime<'_, '_>,
    goal: &str,
    context: &Option<String>,
    plan: &TaskPlan,
    attempt: u32,
) -> Result<BTreeMap<String, SubagentReport>, HandlerError> {
    let waves = topological_waves(plan)
        .map_err(|e| HandlerError::from(TerminalError::new(e.to_string())))?;
    let max_parallel = app.limits.max_parallel_workers.max(1);
    let mut all_results: BTreeMap<String, SubagentReport> = BTreeMap::new();

    for (wave_idx, wave) in waves.iter().enumerate() {
        let parallel_writers = wave.iter().filter(|step| step.writes).count() > 1;
        let host = host_workspace(rt);
        let use_worktrees = parallel_writers && host.is_some();
        let worktrees = if use_worktrees {
            prepare_worktrees(ctx, app, attempt, wave_idx, host.clone().unwrap(), wave).await?
        } else {
            BTreeMap::new()
        };

        let wave_results = dispatch_wave(
            ctx,
            app,
            st,
            rt,
            goal,
            context,
            wave,
            max_parallel,
            use_worktrees,
            &worktrees,
        )
        .await?;

        if use_worktrees {
            let order: Vec<String> = wave
                .iter()
                .filter(|step| step.writes)
                .map(|step| step.id.clone())
                .collect();
            if let Some(conflicted) =
                merge_worktrees(ctx, app, attempt, wave_idx, host.unwrap(), worktrees, order)
                    .await?
            {
                let repair = repair_step(&conflicted);
                let repaired = dispatch_wave(
                    ctx,
                    app,
                    st,
                    rt,
                    goal,
                    context,
                    std::slice::from_ref(&repair),
                    1,
                    false,
                    &BTreeMap::new(),
                )
                .await?;
                for (id, report) in repaired {
                    all_results.insert(id.clone(), report.clone());
                    record_step(ctx, app, st, attempt, wave_idx, &id, report).await?;
                }
            }
        }

        for (id, report) in wave_results {
            all_results.insert(id.clone(), report.clone());
            record_step(ctx, app, st, attempt, wave_idx, &id, report).await?;
        }
    }
    Ok(all_results)
}

fn ordinal_suffix(n: u32) -> &'static str {
    match n % 10 {
        1 if n % 100 != 11 => "st",
        2 if n % 100 != 12 => "nd",
        3 if n % 100 != 13 => "rd",
        _ => "th",
    }
}

/// One journaled synthesis LLM call (phase-05 plan §Session flow): condense
/// the ordered step reports into a final summary for the Judge. Returns the
/// summary AND its token usage so the session folds the draw (the synthesis
/// is a journaled `ctx.run` on the session's own invocation — hard rule 3).
async fn synthesize(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    goal: &str,
    results: &BTreeMap<String, SubagentReport>,
) -> Result<(String, Usage), HandlerError> {
    let (model_id, provider_id, _, max_output) =
        resolve_role_model(app, "summarizer", None).await?;
    let provider = app
        .llm_for(&provider_id)
        .map_err(|e| HandlerError::from(TerminalError::new(e)))?;

    let mut brief = format!("Goal: {goal}\n\nStep results (execution order):\n");
    for (id, report) in results {
        brief.push_str(&format!(
            "- {id} ({}): {} — {}\n",
            report.agent_type, report.status, report.summary
        ));
    }

    let request = ModelRequest::new(
        &model_id,
        "You synthesize subagent step reports into one concise final summary \
         for a Judge. Keep findings, file paths and open problems.",
    )
    .with_messages(vec![Message::user(brief)])
    .with_max_output_tokens(max_output);

    let retry = app.llm_retry.clone();
    let resp: Json<ModelResponse> = ctx
        .run(move || {
            let provider = provider.clone();
            let request = request.clone();
            async move {
                provider
                    .complete(request, None)
                    .await
                    .map(Json)
                    .map_err(llm_to_handler)
            }
        })
        .name("llm.synthesis")
        .retry_policy(retry)
        .await?;
    let resp = resp.into_inner();
    Ok((
        resp.message.text().map(str::to_string).unwrap_or_default(),
        resp.usage,
    ))
}

/// Run every `plan.checks` command in the session sandbox — each a named
/// journaled `ctx.run` step (spec §7 retry table: infra errors retry; a
/// non-zero exit is a VALUE, never an error).
async fn run_checks(
    ctx: &ObjectContext<'_>,
    app: &Arc<AppState>,
    rt: &RestateRuntime<'_, '_>,
    checks: &[String],
) -> Result<Vec<CheckResult>, HandlerError> {
    let sandbox: SandboxHandle = session_sandbox(rt)?.into();
    let mut out = Vec::with_capacity(checks.len());
    for (i, command) in checks.iter().enumerate() {
        let backend = app.sandbox.clone();
        let handle = sandbox.clone();
        let command_clone = command.clone();
        let retry = app.tool_retry.clone();
        let res: Json<CheckResult> = ctx
            .run(move || {
                let backend = backend.clone();
                let handle = handle.clone();
                let command_clone = command_clone.clone();
                async move {
                    let spec = ExecSpec::shell(&command_clone)
                        .with_timeout(Duration::from_secs(120))
                        .with_workdir(".".to_string());
                    let res = backend
                        .exec(&handle, spec)
                        .await
                        .map_err(HandlerError::from)?;
                    let tail: String = String::from_utf8_lossy(&res.combined_output())
                        .chars()
                        .take(2_000)
                        .collect();
                    Ok(Json(CheckResult {
                        command: command_clone.clone(),
                        exit_code: res.exit_code,
                        output_tail: tail,
                    }))
                }
            })
            .name(format!("check.{i}.{command}"))
            .retry_policy(retry)
            .await?;
        out.push(res.into_inner());
    }
    Ok(out)
}

/// Render check results for feedback / error messages (deterministic order).
fn render_checks(check_results: &[CheckResult]) -> String {
    check_results
        .iter()
        .map(|c| {
            format!(
                "`{}` → exit {}: {}",
                c.command,
                c.exit_code,
                if c.output_tail.trim().is_empty() {
                    "(no output)"
                } else {
                    c.output_tail.trim()
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
