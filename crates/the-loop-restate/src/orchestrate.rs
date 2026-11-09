//! Orchestrated mode (phase-05 plan §Session flow): the durable pipeline
//! behind `--mode orchestrated` and `escalate_to_plan`.
//!
//! Flow per attempt: `Planner.plan` → execute steps SEQUENTIALLY via
//! `Worker.execute` (waves land in Phase 6) → synthesis (journaled LLM) →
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
use std::sync::Arc;
use std::time::Duration;

use restate_sdk::prelude::*;
use the_loop_harness::AgentRuntime;
use the_loop_llm::ModelRequest;
use the_loop_sandbox::{ExecSpec, SandboxHandle};
use the_loop_types::{
    Budget, CheckResult, JudgeRequest, JudgeVerdict, Message, ModelResponse, PlanRequest,
    SandboxHandleWire, SubagentHandoff, SubagentReport, TaskPlan, TaskStatus, Usage,
    execution_order,
};

use crate::app::AppState;
use crate::judge::JudgeClient;
use crate::planner::{PlannerClient, resolve_role_model};
use crate::runtime::{RestateRuntime, llm_to_handler};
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

        // 2. Execute steps SEQUENTIALLY in dependency order (waves = Phase 6).
        let ordered = execution_order(&plan).map_err(TerminalError::new)?;
        let mut results: BTreeMap<String, SubagentReport> = BTreeMap::new();
        for step in &ordered {
            let (workspace, budget) = {
                let agents = app.agents.lock().expect("agents lock poisoned");
                let def = agents.definition(&step.agent_type).ok_or_else(|| {
                    HandlerError::from(TerminalError::new(format!(
                        "unknown agent type `{}`",
                        step.agent_type
                    )))
                })?;
                let cost_so_far = rt.loop_().agent.price.cost_usd(
                    st.usage.input_tokens,
                    st.usage.cached_input_tokens,
                    st.usage.output_tokens,
                );
                (
                    def.workspace,
                    Budget {
                        turns: app.limits.max_turns.saturating_sub(st.turn),
                        max_total_tokens: app
                            .limits
                            .max_total_tokens
                            .saturating_sub(st.total_tokens()),
                        max_cost_usd: (app.limits.max_cost_usd - cost_so_far).max(0.0),
                    },
                )
            };
            let handoff = SubagentHandoff {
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
                workspace,
            };
            let report: Json<SubagentReport> = ctx
                .service_client::<WorkerClient>()
                .execute(Json(handoff))
                .call()
                .await?;
            let report = report.into_inner();
            st.usage.add(&report.usage); // workers draw from the session budget
            results.insert(step.id.clone(), report);
        }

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
