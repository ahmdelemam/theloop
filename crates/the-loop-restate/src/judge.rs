//! `Judge` — the evaluation service (phase-05 plan §Judge, harness standard
//! #10: the generating agent must not grade its own work).
//!
//! A plain Restate service. `evaluate` drives the SAME [`QueryLoop::drive`]
//! as every other agent (hard rule 2), with the `judge` agent profile from
//! `config/agents.yaml`: READ-ONLY tools only (read_file, grep, glob_search,
//! git_diff — hard rule 7), the session sandbox attached read-only, and the
//! evidence (worker reports + deterministic check results + synthesis) as
//! the evaluation brief. The loop's final answer must be a schema-valid
//! [`JudgeVerdict`] (internally-tagged — hard rule 4); a malformed verdict
//! is a terminal error, never a silent pass.

use std::sync::Arc;

use restate_sdk::prelude::*;
use the_loop_harness::{AgentRuntime, LoopState, RunOutcome};
use the_loop_types::{JudgeRequest, JudgeVerdict, TaskStatus};

use crate::app::AppState;
use crate::worker::WorkerRuntime;

/// The Judge service; the generated client is `JudgeClient`.
pub struct Judge(pub Arc<AppState>);

#[service]
impl Judge {
    /// Grade the evidence for one orchestrated attempt (phase-05 plan §Judge
    /// implementation): drive the judge loop over the request evidence, then
    /// parse its final answer as a [`JudgeVerdict`].
    #[handler]
    async fn evaluate(
        &self,
        ctx: Context<'_>,
        Json(req): Json<JudgeRequest>,
    ) -> Result<Json<JudgeVerdict>, HandlerError> {
        let app = self.0.clone();
        app.record_invocation(ctx.invocation_id());

        // The judge loop: registry filtered to the agent's read-only
        // allowlist, policy from the definition, max_turns from YAML.
        let loop_ = app
            .subagent_loop("judge")
            .await
            .map_err(|e| HandlerError::from(TerminalError::new(e)))?;

        let rt = WorkerRuntime::new(&ctx, app.clone(), loop_.clone()).await?;
        // SharedReadOnly attach of the SESSION sandbox (hard rule 7: the
        // judge inspects evidence in the workspace — it never writes).
        rt.attach_sandbox(req.sandbox.clone().into());

        let mut st = LoopState::new(rt.uuid().to_string(), "judge", rt.now());
        st.system_prompt = loop_.agent.system_prompt.clone();
        st.status = TaskStatus::Running;
        st.push(the_loop_types::Message::user(render_brief(&req)));

        let outcome = loop_.drive(&rt, &mut st).await;

        match outcome {
            Ok(RunOutcome::Done(answer)) => parse_verdict(&answer.text),
            Ok(RunOutcome::Incomplete(wrap)) => {
                // Budget stop: the wrap-up summary may still carry a usable
                // verdict; otherwise fail loudly.
                parse_verdict(&wrap.summary)
            }
            Ok(RunOutcome::Failed(reason)) => Err(HandlerError::from(TerminalError::new(
                format!("judge loop failed: {reason}"),
            ))),
            Ok(RunOutcome::Cancelled) => {
                Err(restate_sdk::prelude::TerminalError::new_with_code(409, "cancelled").into())
            }
            Ok(RunOutcome::Yielded) => {
                unreachable!("WorkerRuntime::should_yield is always false")
            }
            Err(e) => Err(crate::error::harness_to_handler(e)),
        }
    }
}

/// Render the evaluation brief (deterministic: BTreeMap ordering — spec
/// §6.1/§8). The judge grades EVIDENCE, not claims: it receives the reports,
/// the check outputs and the synthesis, plus read-only tools to dig deeper.
fn render_brief(req: &JudgeRequest) -> String {
    let mut out = String::new();
    out.push_str("## Evaluation task\n");
    out.push_str(&format!("Goal: {}\n", req.goal));
    out.push('\n');
    out.push_str("## Success criteria (grade each one)\n");
    for (i, c) in req.success_criteria.iter().enumerate() {
        out.push_str(&format!("{}. {c}\n", i + 1));
    }
    out.push('\n');
    out.push_str("## Plan\n");
    for step in &req.plan.steps {
        out.push_str(&format!(
            "- {} ({}, depends_on: {}, writes: {}): {}\n",
            step.id,
            step.agent_type,
            if step.depends_on.is_empty() {
                "-".to_string()
            } else {
                step.depends_on.join(",")
            },
            step.writes,
            step.description
        ));
    }
    out.push('\n');
    out.push_str("## Worker reports\n");
    for (id, report) in &req.results {
        out.push_str(&format!(
            "- {id} ({}): status: {} — {}\n",
            report.agent_type, report.status, report.summary
        ));
        if !report.files_changed.is_empty() {
            out.push_str(&format!(
                "  files_changed: [{}]\n",
                report.files_changed.join(", ")
            ));
        }
    }
    out.push('\n');
    out.push_str("## Deterministic checks\n");
    if req.check_results.is_empty() {
        out.push_str("(none)\n");
    }
    for c in &req.check_results {
        out.push_str(&format!(
            "- `{}` → exit {}\n  {}\n",
            c.command, c.exit_code, c.output_tail
        ));
    }
    if let Some(synthesis) = &req.final_synthesis {
        out.push_str("\n## Synthesis\n");
        out.push_str(synthesis);
        out.push('\n');
    }
    out.push_str(
        "\n## Your verdict\n\
         Use the read-only tools (read_file, grep, glob_search, git_diff) to \
         inspect the workspace and verify the evidence before judging. \
         Grade each success criterion against the evidence. Then return ONE \
         flat JSON object, nothing else:\n\
         {\"verdict\": \"approve\", \"summary\": \"...\"} — every criterion met;\n\
         {\"verdict\": \"revise\", \"feedback\": \"...\", \"focus_steps\": [\"step_id\", ...]} — \
         specific gaps, name the steps to redo;\n\
         {\"verdict\": \"reject\", \"reason\": \"...\"} — the goal cannot be met.\n",
    );
    out
}

/// Parse the judge loop's final answer as a verdict (tolerant: exact JSON or
/// the first balanced object). Malformed → terminal error.
fn parse_verdict(text: &str) -> Result<Json<JudgeVerdict>, HandlerError> {
    JudgeVerdict::parse(text)
        .map(Json)
        .map_err(|e| HandlerError::from(TerminalError::new(e)))
}
