//! Plan DAG waves (phase 6). Pure scheduling: topological waves, a fixed
//! concurrency cap, and failed-step reports that do not drop siblings.
//! Restate dispatch lives in `the-loop-restate` and calls [`execute_wave_calls`].

use std::collections::BTreeMap;
use std::future::Future;

use the_loop_types::{PlanStep, SubagentReport, SubagentStatus, TaskPlan, WorkspaceMode};

/// Why a plan cannot be split into waves.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DagError {
    #[error("plan has no steps")]
    Empty,
    #[error("duplicate step id `{0}`")]
    Duplicate(String),
    #[error("step `{step}` depends on unknown step `{dep}`")]
    UnknownDep { step: String, dep: String },
    #[error("plan `depends_on` graph has a cycle")]
    Cycle,
}

/// Workspace for one step. Parallel writers each get an isolated worktree;
/// a single writer shares the parent checkout; readers never write.
pub fn workspace_for(step: &PlanStep, parallel_writers: bool) -> WorkspaceMode {
    match (step.writes, parallel_writers) {
        (false, _) => WorkspaceMode::SharedReadOnly,
        (true, false) => WorkspaceMode::Shared,
        (true, true) => WorkspaceMode::Isolated,
    }
}

/// Kahn waves. Steps inside a wave keep plan order (deterministic replay).
pub fn topological_waves(plan: &TaskPlan) -> Result<Vec<Vec<PlanStep>>, DagError> {
    if plan.steps.is_empty() {
        return Err(DagError::Empty);
    }
    let mut index: BTreeMap<&str, &PlanStep> = BTreeMap::new();
    for step in &plan.steps {
        if index.insert(step.id.as_str(), step).is_some() {
            return Err(DagError::Duplicate(step.id.clone()));
        }
    }
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in &plan.steps {
        indegree.entry(step.id.as_str()).or_insert(0);
        for dep in &step.depends_on {
            if !index.contains_key(dep.as_str()) {
                return Err(DagError::UnknownDep {
                    step: step.id.clone(),
                    dep: dep.clone(),
                });
            }
            *indegree.entry(step.id.as_str()).or_default() += 1;
            dependents
                .entry(dep.as_str())
                .or_default()
                .push(step.id.as_str());
        }
    }

    let mut remaining: Vec<&str> = plan.steps.iter().map(|s| s.id.as_str()).collect();
    let mut waves = Vec::new();
    while !remaining.is_empty() {
        let ready: Vec<&str> = remaining
            .iter()
            .copied()
            .filter(|id| indegree[id] == 0)
            .collect();
        if ready.is_empty() {
            return Err(DagError::Cycle);
        }
        for id in &ready {
            remaining.retain(|r| r != id);
            for next in dependents.get(id).into_iter().flatten() {
                *indegree.get_mut(next).expect("dependent has a degree") -= 1;
            }
        }
        waves.push(ready.iter().map(|id| (*index[*id]).clone()).collect());
    }
    Ok(waves)
}

/// Fixed chunks of at most `max_parallel` steps, in wave order.
pub fn chunk_steps(wave: &[PlanStep], max_parallel: usize) -> Vec<Vec<PlanStep>> {
    let n = max_parallel.max(1);
    wave.chunks(n).map(|c| c.to_vec()).collect()
}

fn is_failed(results: &BTreeMap<String, SubagentReport>, id: &str) -> bool {
    results
        .get(id)
        .map(|r| r.status == SubagentStatus::Failed)
        .unwrap_or(true)
}

async fn run_chunks<F, Fut>(
    chunks: &[Vec<PlanStep>],
    invoke: &mut F,
) -> BTreeMap<String, SubagentReport>
where
    F: FnMut(&PlanStep) -> Fut,
    Fut: Future<Output = Result<SubagentReport, String>>,
{
    let mut results = BTreeMap::new();
    for chunk in chunks {
        let mut futs = Vec::with_capacity(chunk.len());
        for step in chunk {
            let id = step.id.clone();
            let agent = step.agent_type.clone();
            let fut = invoke(step);
            futs.push(async move {
                let report = match fut.await {
                    Ok(report) => report,
                    Err(err) => SubagentReport::failed(&id, &agent, err),
                };
                (id, report)
            });
        }
        for (id, report) in futures::future::join_all(futs).await {
            results.insert(id, report);
        }
    }
    results
}

/// Run one wave. `invoke` is called immediately (so a Restate `.call()` is
/// journaled before the await) and a failure becomes a failed report.
/// Failed steps are retried once; successful reports are left in place.
pub async fn execute_wave_calls<F, Fut>(
    wave: &[PlanStep],
    max_parallel: usize,
    mut invoke: F,
) -> BTreeMap<String, SubagentReport>
where
    F: FnMut(&PlanStep) -> Fut,
    Fut: Future<Output = Result<SubagentReport, String>>,
{
    let chunks = chunk_steps(wave, max_parallel);
    let mut results = run_chunks(&chunks, &mut invoke).await;
    let failed: Vec<PlanStep> = wave
        .iter()
        .filter(|step| is_failed(&results, &step.id))
        .cloned()
        .collect();
    if !failed.is_empty() {
        let retry = chunk_steps(&failed, max_parallel);
        let retried = run_chunks(&retry, &mut invoke).await;
        results.extend(retried);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use the_loop_types::Usage;

    fn step(id: &str, depends_on: &[&str], writes: bool) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            description: id.to_string(),
            agent_type: "implement".to_string(),
            depends_on: depends_on.iter().map(|s| (*s).to_string()).collect(),
            writes,
        }
    }

    fn plan(steps: Vec<PlanStep>) -> TaskPlan {
        TaskPlan {
            steps,
            success_criteria: vec![],
            checks: vec![],
        }
    }

    fn ok_report(step: &PlanStep, summary: &str) -> SubagentReport {
        SubagentReport {
            subagent_id: step.id.clone(),
            agent_type: step.agent_type.clone(),
            status: SubagentStatus::Success,
            summary: summary.to_string(),
            artifacts: vec![],
            files_changed: vec![],
            usage: Usage::default(),
            error: None,
        }
    }

    #[test]
    fn topological_waves_diamond() {
        let waves = topological_waves(&plan(vec![
            step("a", &[], false),
            step("b", &["a"], false),
            step("c", &["a"], true),
            step("d", &["b", "c"], true),
        ]))
        .unwrap();
        let ids: Vec<Vec<&str>> = waves
            .iter()
            .map(|w| w.iter().map(|s| s.id.as_str()).collect())
            .collect();
        assert_eq!(ids, vec![vec!["a"], vec!["b", "c"], vec!["d"]]);
    }

    #[test]
    fn cycle_detection() {
        let err = topological_waves(&plan(vec![
            step("a", &["b"], false),
            step("b", &["a"], false),
        ]))
        .unwrap_err();
        assert_eq!(err, DagError::Cycle);

        let err = topological_waves(&plan(vec![step("a", &["missing"], false)])).unwrap_err();
        assert!(matches!(err, DagError::UnknownDep { .. }));
    }

    #[test]
    fn wave_respects_max_parallel() {
        let wave: Vec<PlanStep> = (0..6).map(|i| step(&format!("s{i}"), &[], false)).collect();
        let chunks = chunk_steps(&wave, 4);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 4);
        assert_eq!(chunks[1].len(), 2);
        assert_eq!(chunk_steps(&wave, 0).len(), 6);
    }

    #[tokio::test]
    async fn parallel_wave_mock() {
        let wave = vec![
            step("a", &[], false),
            step("b", &[], false),
            step("c", &[], true),
        ];
        let calls: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let b_calls: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let b_calls_c = b_calls.clone();
        let results = execute_wave_calls(&wave, 4, move |step| {
            let calls_c = calls_c.clone();
            let b_calls_c = b_calls_c.clone();
            let id = step.id.clone();
            let step = step.clone();
            async move {
                calls_c.fetch_add(1, Ordering::SeqCst);
                if id == "b" {
                    let n = b_calls_c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return Err("boom".to_string());
                    }
                }
                Ok(ok_report(&step, &format!("{id}-ok")))
            }
        })
        .await;

        assert_eq!(results.len(), 3);
        assert_eq!(results["a"].summary, "a-ok");
        assert_eq!(results["c"].summary, "c-ok");
        assert_eq!(results["b"].status, SubagentStatus::Success);
        assert_eq!(results["b"].summary, "b-ok");
        // a, c once; b twice (failure + retry).
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(b_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn workspace_modes() {
        let read = step("r", &[], false);
        let write = step("w", &[], true);
        assert_eq!(workspace_for(&read, true), WorkspaceMode::SharedReadOnly);
        assert_eq!(workspace_for(&write, false), WorkspaceMode::Shared);
        assert_eq!(workspace_for(&write, true), WorkspaceMode::Isolated);
    }
}
