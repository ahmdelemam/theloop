//! Planner / Judge wire types (phase-05 plan §Types): everything that crosses
//! the durable `Planner` and `Judge` service RPC boundaries.
//!
//! Plain serde data; [`TaskPlan`], [`PlanStep`], [`CheckResult`] and
//! [`JudgeVerdict`] additionally derive `schemars::JsonSchema` so
//! `complete_structured` can emit strict JSON schemas for them
//! (agent-loop-spec §2 structured-output note).
//!
//! **Why [`JudgeVerdict`] is internally tagged** (phase-05 plan, hard rule):
//! `#[serde(tag = "verdict")]` produces a *flat* JSON object
//! (`{"verdict": "approve", "summary": ...}`) that strict structured-output
//! modes accept; serde's default externally-tagged form
//! (`{"Approve": {...}}`) often does not.

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::session::SandboxHandleWire;
use crate::subagent::SubagentReport;

/// Session execution mode (phase-05 plan §mode routing). `Direct` is the
/// default: a plain submit drives the ONE main loop, no Planner call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Main agent loop only (default).
    #[default]
    Direct,
    /// Planner → workers → deterministic checks → Judge.
    Orchestrated,
}

impl fmt::Display for SessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SessionMode::Direct => "direct",
            SessionMode::Orchestrated => "orchestrated",
        })
    }
}

impl std::str::FromStr for SessionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(SessionMode::Direct),
            "orchestrated" => Ok(SessionMode::Orchestrated),
            other => Err(format!(
                "unknown mode `{other}` (expected `direct` | `orchestrated`)"
            )),
        }
    }
}

/// The planner's structured output (phase-05 plan §Types): 2–8 steps, a
/// rubric for the Judge, and deterministic check commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskPlan {
    pub steps: Vec<PlanStep>,
    /// Rubric items the Judge grades individually.
    pub success_criteria: Vec<String>,
    /// Deterministic commands run in the sandbox BEFORE the Judge
    /// (e.g. `cargo test -p parser`); pass/fail is not up to an LLM.
    pub checks: Vec<String>,
}

/// One step of a [`TaskPlan`] (phase-05 plan §Types). `writes` drives
/// workspace isolation in Phase 6 (parallel waves); Phase 5 executes steps
/// sequentially and ignores it beyond validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    /// Agent type from `config/agents.yaml` (validated by [`validate_plan`]).
    pub agent_type: String,
    /// Step ids this step depends on (must form a DAG).
    pub depends_on: Vec<String>,
    pub writes: bool,
}

/// The Judge's structured output (phase-05 plan §Types). Internally tagged —
/// see the module docs for why (hard rule 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum JudgeVerdict {
    /// The work meets every success criterion; `summary` becomes the final
    /// answer.
    Approve { summary: String },
    /// Rework needed: `feedback` goes back to the Planner; `focus_steps`
    /// names the step ids to re-plan.
    Revise {
        feedback: String,
        focus_steps: Vec<String>,
    },
    /// The goal cannot be met; the session fails with `reason`.
    Reject { reason: String },
}

impl JudgeVerdict {
    /// Parse a verdict from model text: the exact JSON object, or the first
    /// balanced `{...}` block (models wrap strict output in prose).
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if let Ok(v) = serde_json::from_str(trimmed) {
            return Ok(v);
        }
        let start = trimmed.find('{').ok_or_else(|| {
            format!(
                "verdict is not a JSON object: {:.200}",
                text.replace('\n', " ")
            )
        })?;
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        for (i, c) in trimmed[start..].char_indices() {
            match c {
                '"' if !escaped => in_string = !in_string,
                '\\' if in_string => escaped = !escaped,
                _ => escaped = false,
            }
            if in_string {
                continue;
            }
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let block = &trimmed[start..start + i + 1];
                        return serde_json::from_str(block)
                            .map_err(|e| format!("verdict block is invalid: {e}"));
                    }
                }
                _ => {}
            }
        }
        Err("verdict has no closing `}`".to_string())
    }
}

/// Planner service request (phase-05 plan §Planner).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanRequest {
    pub goal: String,
    /// Model alias override; falls back to the `planner` registry role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Prior-attempt feedback on a Revise loop (empty on the first plan).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// One deterministic check execution (phase-05 plan §verification order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckResult {
    pub command: String,
    pub exit_code: i32,
    /// Tail of the combined output (bounded — never a full log dump).
    pub output_tail: String,
}

/// Judge service request (phase-05 plan §Judge). Carries the EVIDENCE — the
/// worker reports, the deterministic check results and the synthesis — plus
/// the session sandbox so the Judge's read-only tools can inspect files and
/// diffs directly (it grades evidence, not claims).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeRequest {
    pub goal: String,
    pub success_criteria: Vec<String>,
    pub plan: TaskPlan,
    /// step_id → report, in the plan's execution order (BTreeMap: the prompt
    /// renders deterministically — spec §6.1/§8).
    pub results: BTreeMap<String, SubagentReport>,
    pub check_results: Vec<CheckResult>,
    pub final_synthesis: Option<String>,
    /// The session sandbox (SharedReadOnly attach for the Judge's tools).
    pub sandbox: SandboxHandleWire,
    /// Model alias override; falls back to the `judge` registry role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Validate a [`TaskPlan`] (phase-05 plan, hard rule 8): at least one step,
/// every step has a non-empty id/description, every `agent_type` is a known
/// spawnable agent, every `depends_on` target exists, and the dependency
/// graph is acyclic.
pub fn validate_plan(plan: &TaskPlan, known_agent_types: &[String]) -> Result<(), String> {
    if plan.steps.is_empty() {
        return Err("plan has no steps".to_string());
    }
    for step in &plan.steps {
        if step.id.trim().is_empty() {
            return Err("plan step with empty id".to_string());
        }
        if step.description.trim().is_empty() {
            return Err(format!("step `{}` has an empty description", step.id));
        }
        if !known_agent_types.iter().any(|k| k == &step.agent_type) {
            return Err(format!(
                "step `{}`: unknown agent type `{}` (known: {})",
                step.id,
                step.agent_type,
                known_agent_types.join(", ")
            ));
        }
    }
    let ids: Vec<&str> = plan.steps.iter().map(|s| s.id.as_str()).collect();
    for step in &plan.steps {
        for dep in &step.depends_on {
            if !ids.iter().any(|id| id == dep) {
                return Err(format!(
                    "step `{}` depends on unknown step `{dep}`",
                    step.id
                ));
            }
        }
    }
    // Acyclic: Kahn's algorithm (deterministic — no hash iteration).
    let mut out_edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut in_degree: BTreeMap<&str, usize> = BTreeMap::new();
    for step in &plan.steps {
        in_degree.entry(step.id.as_str()).or_default();
        for dep in &step.depends_on {
            out_edges
                .entry(dep.as_str())
                .or_default()
                .push(step.id.as_str());
            *in_degree.entry(step.id.as_str()).or_default() += 1;
        }
    }
    let mut queue: Vec<&str> = in_degree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = 0usize;
    while let Some(id) = queue.pop() {
        visited += 1;
        for next in out_edges.get(id).cloned().unwrap_or_default() {
            let d = in_degree.get_mut(next).expect("edge target in degree");
            *d -= 1;
            if *d == 0 {
                queue.push(next);
            }
        }
    }
    if visited != plan.steps.len() {
        return Err("plan `depends_on` graph has a cycle".to_string());
    }
    Ok(())
}

/// Execution order: steps sorted so every `depends_on` target runs first;
/// independent steps keep their plan order (deterministic). The plan must
/// already pass [`validate_plan`].
pub fn execution_order(plan: &TaskPlan) -> Result<Vec<PlanStep>, String> {
    if plan.steps.is_empty() {
        return Err("plan has no steps".to_string());
    }
    // Agent types are validated by the caller against its known set; here we
    // only order (and detect cycles) structurally.
    let mut remaining: Vec<&PlanStep> = plan.steps.iter().collect();
    let mut done: Vec<String> = Vec::new();
    let mut ordered: Vec<PlanStep> = Vec::new();
    while !remaining.is_empty() {
        let before = remaining.len();
        let mut i = 0;
        while i < remaining.len() {
            if remaining[i]
                .depends_on
                .iter()
                .all(|d| done.iter().any(|x| x == d))
            {
                ordered.push(remaining[i].clone());
                done.push(remaining[i].id.clone());
                remaining.remove(i);
            } else {
                i += 1;
            }
        }
        if remaining.len() == before {
            return Err("plan `depends_on` graph has a cycle".to_string());
        }
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn plan() -> TaskPlan {
        TaskPlan {
            steps: vec![
                PlanStep {
                    id: "s1".into(),
                    description: "explore".into(),
                    agent_type: "explore".into(),
                    depends_on: vec![],
                    writes: false,
                },
                PlanStep {
                    id: "s2".into(),
                    description: "implement".into(),
                    agent_type: "implement".into(),
                    depends_on: vec!["s1".into()],
                    writes: true,
                },
            ],
            success_criteria: vec!["tests pass".into()],
            checks: vec!["cargo test".into()],
        }
    }

    #[test]
    fn plan_serde_roundtrip() {
        let json = serde_json::to_string(&plan()).unwrap();
        let back: TaskPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plan());
    }

    #[test]
    fn mode_parse_and_display() {
        assert_eq!(
            SessionMode::from_str("direct").unwrap(),
            SessionMode::Direct
        );
        assert_eq!(
            SessionMode::from_str("orchestrated").unwrap(),
            SessionMode::Orchestrated
        );
        assert!(SessionMode::from_str("sideways").is_err());
        assert_eq!(SessionMode::Orchestrated.to_string(), "orchestrated");
    }

    #[test]
    fn validate_plan_rules() {
        let known = vec!["explore".to_string(), "implement".to_string()];
        validate_plan(&plan(), &known).unwrap();

        // Empty steps.
        let mut empty = plan();
        empty.steps.clear();
        assert!(
            validate_plan(&empty, &known)
                .unwrap_err()
                .contains("no steps")
        );

        // Unknown agent type.
        let mut ghost = plan();
        ghost.steps[0].agent_type = "ghost".into();
        let err = validate_plan(&ghost, &known).unwrap_err();
        assert!(err.contains("unknown agent type `ghost`"), "{err}");

        // Unknown dependency target.
        let mut bad_dep = plan();
        bad_dep.steps[0].depends_on = vec!["nope".into()];
        assert!(
            validate_plan(&bad_dep, &known)
                .unwrap_err()
                .contains("unknown step `nope`")
        );

        // Cycle.
        let mut cycle = plan();
        cycle.steps[0].depends_on = vec!["s2".into()];
        assert!(validate_plan(&cycle, &known).unwrap_err().contains("cycle"));
    }

    #[test]
    fn execution_order_respects_dependencies() {
        let mut p = TaskPlan {
            steps: vec![
                PlanStep {
                    id: "a".into(),
                    description: "a".into(),
                    agent_type: "explore".into(),
                    depends_on: vec![],
                    writes: false,
                },
                PlanStep {
                    id: "b".into(),
                    description: "b".into(),
                    agent_type: "explore".into(),
                    depends_on: vec!["c".into()],
                    writes: false,
                },
                PlanStep {
                    id: "c".into(),
                    description: "c".into(),
                    agent_type: "explore".into(),
                    depends_on: vec!["a".into()],
                    writes: false,
                },
            ],
            success_criteria: vec![],
            checks: vec![],
        };
        let order = execution_order(&p).unwrap();
        let ids: Vec<&str> = order.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "c", "b"]);
        // a → b while b → a already holds = a real cycle.
        p.steps[0].depends_on = vec!["b".into()];
        assert!(execution_order(&p).unwrap_err().contains("cycle"));
    }

    /// `verdict_schema_strict` (phase-05 test table): the serialized verdict
    /// is a FLAT object with a `verdict` string field — no externally-tagged
    /// envelope — and the schemars schema's branches each carry that flat
    /// `verdict` const (what strict structured-output modes need).
    #[test]
    fn verdict_schema_strict() {
        // Serialization: flat object, `verdict` is a plain string field.
        let v = serde_json::to_value(JudgeVerdict::Approve {
            summary: "ok".into(),
        })
        .unwrap();
        let obj = v.as_object().expect("verdict must serialize as an object");
        assert_eq!(obj["verdict"], serde_json::json!("approve"));
        assert_eq!(obj["summary"], serde_json::json!("ok"));
        // No externally-tagged envelope: variant names must not be keys.
        assert!(obj.get("Approve").is_none());
        assert!(obj.get("Revise").is_none());
        assert!(obj.get("Reject").is_none());

        let revise = serde_json::to_value(JudgeVerdict::Revise {
            feedback: "try again".into(),
            focus_steps: vec!["s1".into()],
        })
        .unwrap();
        assert_eq!(revise["verdict"], serde_json::json!("revise"));

        // Schema: root carries no variant-name properties; every branch has
        // a flat `verdict` const string field.
        let schema = schemars::schema_for!(JudgeVerdict);
        let schema_json = serde_json::to_value(&schema).unwrap();
        assert!(
            schema_json.get("Approve").is_none(),
            "schema must not be externally tagged: {schema_json}"
        );
        let branches = schema_json["oneOf"].as_array().expect("oneOf branches");
        assert_eq!(branches.len(), 3);
        for branch in branches {
            let props = branch["properties"].as_object().expect("flat properties");
            let verdict = &props["verdict"];
            assert!(
                verdict["const"].is_string(),
                "branch must carry a string `verdict` const: {verdict}"
            );
            assert_eq!(props["verdict"]["type"], serde_json::json!("string"));
        }
    }

    #[test]
    fn verdict_parse_handles_wrapped_and_exact_json() {
        let exact =
            JudgeVerdict::parse(r#"{"verdict":"reject","reason":"cannot be done"}"#).unwrap();
        assert_eq!(
            exact,
            JudgeVerdict::Reject {
                reason: "cannot be done".into()
            }
        );

        let wrapped = JudgeVerdict::parse(
            "Here is my assessment.\n```json\n{\"verdict\":\"approve\",\"summary\":\"good\"}\n```",
        )
        .unwrap();
        assert_eq!(
            wrapped,
            JudgeVerdict::Approve {
                summary: "good".into()
            }
        );

        assert!(JudgeVerdict::parse("no json here at all").is_err());
    }

    #[test]
    fn check_result_serde_roundtrip() {
        let c = CheckResult {
            command: "cargo test".into(),
            exit_code: 0,
            output_tail: "all good".into(),
        };
        let json = serde_json::to_string(&c).unwrap();
        let back: CheckResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }
}
