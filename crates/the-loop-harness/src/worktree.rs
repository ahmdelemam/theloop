//! Git worktrees for parallel writing steps (phase 6). Each writer commits
//! on `tl/{step_id}`; the parent merges those branches in plan order.
//! A conflict is left in the tree and surfaced as a repair step.

use std::path::{Path, PathBuf};
use std::process::Command;

use the_loop_types::PlanStep;

use crate::error::HarnessError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeStatus {
    Clean,
    Conflict,
}

fn git(cwd: &Path, args: &[&str]) -> Result<std::process::Output, HarnessError> {
    let output = Command::new("git")
        .arg("-c")
        .arg("safe.directory=*")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "the-loop")
        .env("GIT_AUTHOR_EMAIL", "the-loop@localhost")
        .env("GIT_COMMITTER_NAME", "the-loop")
        .env("GIT_COMMITTER_EMAIL", "the-loop@localhost")
        .output()?;
    Ok(output)
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String, HarnessError> {
    let output = git(cwd, args)?;
    if !output.status.success() {
        return Err(HarnessError::Tool(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn sanitize_id(step_id: &str) -> String {
    let cleaned: String = step_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "step".to_string()
    } else {
        cleaned
    }
}

pub fn branch_name(step_id: &str) -> String {
    format!("tl/{}", sanitize_id(step_id))
}

/// `git init` (if needed) and a base commit. Returns `HEAD`.
pub fn ensure_base_commit(workspace: &Path) -> Result<String, HarnessError> {
    std::fs::create_dir_all(workspace)?;
    if !workspace.join(".git").exists() {
        git_ok(workspace, &["init", "-b", "main"])?;
    }
    git_ok(workspace, &["add", "-A"])?;
    let dirty = !git_ok(workspace, &["status", "--porcelain"])?.is_empty();
    let has_head = git(workspace, &["rev-parse", "--verify", "HEAD"])?
        .status
        .success();
    if dirty || !has_head {
        if !has_head && !dirty {
            git_ok(workspace, &["commit", "--allow-empty", "-m", "base"])?;
        } else {
            git_ok(workspace, &["commit", "-m", "base"])?;
        }
    }
    git_ok(workspace, &["rev-parse", "HEAD"])
}

fn worktree_dest(workspace: &Path, step_id: &str) -> PathBuf {
    let parent = workspace.parent().unwrap_or(workspace);
    parent.join("worktrees").join(sanitize_id(step_id))
}

/// `git worktree add` for `step_id`. Idempotent when the directory exists.
pub fn add_worktree(workspace: &Path, step_id: &str) -> Result<PathBuf, HarnessError> {
    let dest = worktree_dest(workspace, step_id);
    if dest.join(".git").exists() {
        return Ok(dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let branch = branch_name(step_id);
    let dest_s = dest.display().to_string();
    let exists = git(
        workspace,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )?
    .status
    .success();
    if exists {
        git_ok(workspace, &["worktree", "add", &dest_s, &branch])?;
    } else {
        git_ok(
            workspace,
            &["worktree", "add", "-b", &branch, &dest_s, "HEAD"],
        )?;
    }
    Ok(dest)
}

/// Commit whatever the writer left in its worktree. No-op when clean.
pub fn commit_worktree(worktree: &Path, step_id: &str) -> Result<(), HarnessError> {
    git_ok(worktree, &["add", "-A"])?;
    if git_ok(worktree, &["status", "--porcelain"])?.is_empty() {
        return Ok(());
    }
    git_ok(
        worktree,
        &["commit", "-m", &format!("step {}", sanitize_id(step_id))],
    )?;
    Ok(())
}

/// Merge `tl/{step_id}` into `workspace` with `--no-ff`. A conflict is left
/// in the working tree for the repair step.
pub fn merge_branch(workspace: &Path, step_id: &str) -> Result<MergeStatus, HarnessError> {
    let branch = branch_name(step_id);
    let message = format!("merge {branch}");
    let output = git(workspace, &["merge", "--no-ff", "-m", &message, &branch])?;
    if output.status.success() {
        return Ok(MergeStatus::Clean);
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if text.to_ascii_lowercase().contains("conflict") {
        Ok(MergeStatus::Conflict)
    } else {
        Err(HarnessError::Tool(format!(
            "git merge {branch} failed: {}",
            text.trim()
        )))
    }
}

/// Implement-agent step that resolves a conflict left by `step_id`.
pub fn repair_step(step_id: &str) -> PlanStep {
    PlanStep {
        id: format!("merge-repair-{step_id}"),
        description: format!(
            "Resolve the git merge conflict left by step `{step_id}`. Keep both sides and leave the tree buildable."
        ),
        agent_type: "implement".to_string(),
        depends_on: Vec::new(),
        writes: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("README.md"), "base\n").unwrap();
        ensure_base_commit(&ws).unwrap();
        (tmp, ws)
    }

    #[test]
    fn parallel_writers_isolated() {
        let (_tmp, ws) = workspace();
        let a = add_worktree(&ws, "a").unwrap();
        let b = add_worktree(&ws, "b").unwrap();
        assert_ne!(a, b);
        std::fs::write(a.join("a.txt"), "from a\n").unwrap();
        std::fs::write(b.join("b.txt"), "from b\n").unwrap();
        commit_worktree(&a, "a").unwrap();
        commit_worktree(&b, "b").unwrap();
        assert_eq!(merge_branch(&ws, "a").unwrap(), MergeStatus::Clean);
        assert_eq!(merge_branch(&ws, "b").unwrap(), MergeStatus::Clean);
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "from a\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("b.txt")).unwrap(),
            "from b\n"
        );
        assert!(ws.join("README.md").is_file());
    }

    #[test]
    fn merge_conflict_triggers_repair() {
        let (_tmp, ws) = workspace();
        let a = add_worktree(&ws, "a").unwrap();
        let b = add_worktree(&ws, "b").unwrap();
        std::fs::write(a.join("README.md"), "from a\n").unwrap();
        std::fs::write(b.join("README.md"), "from b\n").unwrap();
        commit_worktree(&a, "a").unwrap();
        commit_worktree(&b, "b").unwrap();
        assert_eq!(merge_branch(&ws, "a").unwrap(), MergeStatus::Clean);
        assert_eq!(merge_branch(&ws, "b").unwrap(), MergeStatus::Conflict);
        let conflicted = std::fs::read_to_string(ws.join("README.md")).unwrap();
        assert!(conflicted.contains("<<<<<<<"), "{conflicted}");
        let repair = repair_step("b");
        assert_eq!(repair.id, "merge-repair-b");
        assert_eq!(repair.agent_type, "implement");
        assert!(repair.writes);
    }
}
