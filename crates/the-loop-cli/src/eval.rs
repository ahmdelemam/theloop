//! Offline eval report. The runner executes a task's command grader. It does
//! not call a model or Restate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
struct SuiteFile {
    name: String,
    tasks: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TaskFile {
    id: String,
    grader: Grader,
}

#[derive(Debug, Clone, Deserialize)]
struct Grader {
    #[serde(rename = "type")]
    kind: String,
    run: String,
}

#[derive(Debug, Clone)]
pub struct TrialResult {
    pub task_id: String,
    pub trial: u32,
    pub passed: bool,
    pub cost_usd: f64,
}

pub fn run_grader(dir: &Path, command: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn pass_at_1(results: &[TrialResult]) -> f64 {
    if results.is_empty() {
        return 0.0;
    }
    let passed = results.iter().filter(|trial| trial.passed).count();
    passed as f64 / results.len() as f64
}

/// Fraction of tasks whose first `k` trials all passed.
pub fn pass_pow_k(results: &[TrialResult], k: u32) -> f64 {
    let mut grouped: BTreeMap<&str, Vec<&TrialResult>> = BTreeMap::new();
    for trial in results {
        grouped.entry(&trial.task_id).or_default().push(trial);
    }
    if grouped.is_empty() {
        return 0.0;
    }
    let ok = grouped
        .values()
        .filter(|trials| {
            trials.len() >= k as usize && trials.iter().take(k as usize).all(|trial| trial.passed)
        })
        .count();
    ok as f64 / grouped.len() as f64
}

pub fn regression_note(
    current_pass: f64,
    current_cost: f64,
    baseline_pass: f64,
    baseline_cost: f64,
) -> Option<String> {
    let mut notes = Vec::new();
    if baseline_pass - current_pass > 0.05 {
        notes.push(format!(
            "pass@1 {current_pass:.3} dropped from {baseline_pass:.3}"
        ));
    }
    if baseline_cost > 0.0 && (current_cost - baseline_cost) / baseline_cost > 0.20 {
        notes.push(format!(
            "cost {current_cost:.4} rose from {baseline_cost:.4}"
        ));
    }
    if notes.is_empty() {
        None
    } else {
        Some(format!("REGRESSION: {}", notes.join("; ")))
    }
}

#[derive(Debug, Deserialize)]
struct BaselineFile {
    pass_at_1: f64,
    cost_usd: f64,
}

pub fn run_suite(repo_root: &Path, suite_rel: &Path, out_dir: &Path) -> anyhow::Result<String> {
    let suite_path = if suite_rel.is_absolute() {
        suite_rel.to_path_buf()
    } else {
        repo_root.join(suite_rel)
    };
    let suite: SuiteFile = serde_yaml::from_str(&std::fs::read_to_string(&suite_path)?)?;
    std::fs::create_dir_all(out_dir)?;
    let mut results = Vec::new();
    for task_rel in &suite.tasks {
        let task_dir = repo_root.join(task_rel);
        let task: TaskFile =
            serde_yaml::from_str(&std::fs::read_to_string(task_dir.join("task.yaml"))?)?;
        if task.grader.kind != "command" {
            anyhow::bail!("{} grader {} is not implemented", task.id, task.grader.kind);
        }
        let passed = run_grader(&task_dir, &task.grader.run);
        results.push(TrialResult {
            task_id: task.id,
            trial: 1,
            passed,
            cost_usd: 0.0,
        });
    }
    let mut jsonl = String::new();
    for trial in &results {
        jsonl.push_str(
            &serde_json::json!({
                "task_id": trial.task_id,
                "trial": trial.trial,
                "passed": trial.passed,
                "cost_usd": trial.cost_usd,
            })
            .to_string(),
        );
        jsonl.push('\n');
    }
    std::fs::write(out_dir.join("results.jsonl"), jsonl)?;
    let pass = pass_at_1(&results);
    let reliable = pass_pow_k(&results, 1);
    let cost: f64 = results.iter().map(|trial| trial.cost_usd).sum();
    let baseline_path = repo_root.join("eval-results/baseline.json");
    let regression = std::fs::read_to_string(&baseline_path)
        .ok()
        .and_then(|text| serde_json::from_str::<BaselineFile>(&text).ok())
        .and_then(|base| regression_note(pass, cost, base.pass_at_1, base.cost_usd));
    let mut report = format!(
        "# {}\n\npass@1: {pass:.3}\npass^1: {reliable:.3}\ncost_usd: {cost:.4}\n\n",
        suite.name
    );
    for trial in &results {
        report.push_str(&format!(
            "- {} trial {}: {}\n",
            trial.task_id,
            trial.trial,
            if trial.passed { "pass" } else { "fail" }
        ));
    }
    if let Some(note) = &regression {
        report.push('\n');
        report.push_str(note);
        report.push('\n');
    }
    std::fs::write(out_dir.join("report.md"), &report)?;
    Ok(report)
}

pub fn default_repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grader_command_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.sh"), "exit 0\n").unwrap();
        std::fs::write(dir.path().join("bad.sh"), "exit 1\n").unwrap();
        assert!(run_grader(dir.path(), "sh ok.sh"));
        assert!(!run_grader(dir.path(), "sh bad.sh"));
    }

    #[test]
    fn report_flags_regression() {
        assert!(
            regression_note(0.90, 1.0, 1.0, 1.0)
                .unwrap()
                .contains("pass@1")
        );
        assert!(
            regression_note(1.0, 1.3, 1.0, 1.0)
                .unwrap()
                .contains("cost")
        );
        assert!(regression_note(0.96, 1.1, 1.0, 1.0).is_none());
        let results = vec![
            TrialResult {
                task_id: "a".into(),
                trial: 1,
                passed: true,
                cost_usd: 0.0,
            },
            TrialResult {
                task_id: "a".into(),
                trial: 2,
                passed: false,
                cost_usd: 0.0,
            },
        ];
        assert!((pass_at_1(&results) - 0.5).abs() < 1e-9);
        assert_eq!(pass_pow_k(&results, 2), 0.0);
    }

    #[test]
    fn suite_writes_jsonl_and_report() {
        let root = default_repo_root();
        let out = tempfile::tempdir().unwrap();
        let report = run_suite(&root, Path::new("evals/suites/smoke.yaml"), out.path()).unwrap();
        assert!(report.contains("pass@1: 1.000"), "{report}");
        let jsonl = std::fs::read_to_string(out.path().join("results.jsonl")).unwrap();
        assert!(jsonl.contains("\"passed\":true"), "{jsonl}");
        assert!(out.path().join("report.md").is_file());
    }
}
