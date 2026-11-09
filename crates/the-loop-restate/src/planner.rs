//! `Planner` — the plan-decomposition service (phase-05 plan §Planner).
//!
//! A plain Restate service: one durable `ctx.run` LLM call producing a
//! strict-schema [`TaskPlan`] via [`complete_structured`], then structural
//! validation (hard rule 8: no empty steps, known agent types, acyclic
//! `depends_on`). Malformed plans surface as terminal errors — retrying a
//! schema-invalid generation is the LLM's job, done here by re-planning with
//! feedback in the orchestrated loop.

use std::sync::Arc;

use restate_sdk::prelude::*;
use the_loop_harness::HarnessError;
use the_loop_llm::structured::complete_structured;
use the_loop_llm::{ModelCaps, ModelRequest};
use the_loop_types::{Message, PlanRequest, TaskPlan, validate_plan};

use crate::app::AppState;
use crate::runtime::llm_to_handler;

/// The Planner service; the generated client is `PlannerClient`.
pub struct Planner(pub Arc<AppState>);

#[service]
impl Planner {
    /// Decompose a goal into a validated [`TaskPlan`] (phase-05 plan §Planner
    /// implementation): planner prompt + goal, strict JSON schema, one
    /// journaled LLM step with the LLM retry policy, then validation.
    #[handler]
    async fn plan(
        &self,
        ctx: Context<'_>,
        Json(req): Json<PlanRequest>,
    ) -> Result<Json<TaskPlan>, HandlerError> {
        let app = self.0.clone();
        app.record_invocation(ctx.invocation_id());

        let (model_id, provider_id, caps, max_output) =
            resolve_role_model(&app, "planner", req.model.as_deref()).await?;
        let provider = app
            .llm_for(&provider_id)
            .map_err(|e| HandlerError::from(TerminalError::new(e)))?;

        // Prompt: config/prompts/planner.md + the spawnable agent enum
        // (deterministic order — BTreeMap, spec §6.1).
        let mut system = app.prompt("planner").map_err(TerminalError::new)?;
        let known: Vec<String> = {
            let agents = app.agents.lock().expect("agents lock poisoned");
            agents.spawnable_types()
        };
        if !known.is_empty() {
            system.push_str(&format!(
                "\n\nAllowed agent_types (assign each step ONE of these): {}",
                known.join(", ")
            ));
        }

        let request = ModelRequest::new(&model_id, system)
            .with_messages(vec![Message::user(format!(
                "Goal: {}\n\nPrior feedback / context (empty on the first attempt):\n{}",
                req.goal,
                req.context.unwrap_or_default()
            ))])
            .with_max_output_tokens(max_output);

        let retry = app.llm_retry.clone();
        let plan: Json<TaskPlan> = ctx
            .run(move || {
                let provider = provider.clone();
                let caps = caps.clone();
                let request = request.clone();
                async move {
                    complete_structured::<TaskPlan>(&*provider, &caps, request)
                        .await
                        .map(Json)
                        .map_err(llm_to_handler)
                }
            })
            .name("planner.plan")
            .retry_policy(retry)
            .await?;
        let plan = plan.into_inner();

        // Hard rule 8: validate against the KNOWN agents (the enum the
        // prompt advertised). Unknown agent type → terminal error.
        let known: Vec<String> = {
            let agents = app.agents.lock().expect("agents lock poisoned");
            agents.spawnable_types()
        };
        validate_plan(&plan, &known).map_err(TerminalError::new)?;

        Ok(Json(plan))
    }
}

/// Resolve (model_id, provider_id, caps, max_output_tokens) for a service
/// role (phase-05 plan §model routing): an explicit request override wins,
/// then the registry role (`planner`/`judge`/`summarizer`), then — when the
/// registry has no such role (tests seed no registry) — the app's main loop
/// profile, whose provider is the seeded mock.
pub(crate) async fn resolve_role_model(
    app: &Arc<AppState>,
    role: &str,
    explicit: Option<&str>,
) -> Result<(String, String, ModelCaps, u32), HandlerError> {
    let registry = &app.registry;
    let fallback = |e: String| HandlerError::from(TerminalError::new(e));
    if let Some(alias) = explicit {
        let entry = registry
            .resolve(alias)
            .map_err(|e| fallback(e.to_string()))?;
        return Ok((
            entry.id.clone(),
            entry.provider.clone(),
            entry.supports.clone(),
            entry.max_output_tokens,
        ));
    }
    if let Some(alias) = registry_role_alias(registry, role) {
        let entry = registry
            .resolve(alias)
            .map_err(|e| fallback(e.to_string()))?;
        return Ok((
            entry.id.clone(),
            entry.provider.clone(),
            entry.supports.clone(),
            entry.max_output_tokens,
        ));
    }
    // No role configured: use the app's main loop profile (tests).
    let loop_ = app.loop_for("main", None, None).await.map_err(fallback)?;
    Ok((
        loop_.agent.model_id.clone(),
        loop_.agent.model_provider.clone(),
        loop_.agent.caps.clone(),
        loop_.agent.max_output_tokens,
    ))
}

/// The alias a role maps to, when configured (spec §12 roles table).
fn registry_role_alias<'a>(
    registry: &'a the_loop_llm::ModelRegistry,
    role: &str,
) -> Option<&'a String> {
    match role {
        "planner" => registry.roles.planner.as_ref(),
        "judge" => registry.roles.judge.as_ref(),
        "summarizer" => registry.roles.summarizer.as_ref(),
        "worker" => registry.roles.worker.as_ref(),
        "main" => Some(&registry.roles.main),
        _ => None,
    }
}
