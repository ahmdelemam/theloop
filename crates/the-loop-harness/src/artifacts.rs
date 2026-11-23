//! Artifact storage: spilling large tool outputs and scratchpads to
//! `artifacts/{session}/` (spec §5.4, phase-02 stage 3).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use the_loop_types::ArtifactRef;

use crate::error::HarnessError;

/// Where the harness stores spill files and scratchpads.
pub trait ArtifactStore: Send + Sync {
    /// Write a spilled tool output; returns the workspace-relative path
    /// (`tool-outputs/{tool_use_id}.txt`).
    fn write_tool_output(
        &self,
        session_id: &str,
        tool_use_id: &str,
        content: &str,
    ) -> Result<String, HarnessError>;

    /// Read back a spilled tool output (full text).
    fn read_tool_output(
        &self,
        session_id: &str,
        rel_path: &str,
    ) -> Result<Option<String>, HarnessError>;

    /// Append a line to the session scratchpad.
    fn append_scratchpad(&self, session_id: &str, line: &str) -> Result<(), HarnessError>;

    /// Last `max_chars` characters of the scratchpad, if it exists.
    fn scratchpad_tail(
        &self,
        session_id: &str,
        max_chars: usize,
    ) -> Result<Option<String>, HarnessError>;

    /// Absolute scratchpad path for the tail-reminder pointer.
    fn scratchpad_path(&self, session_id: &str) -> String;

    /// Write `content` at a session-relative path. Returns a K/V ref; the
    /// bytes stay on disk (phase 6).
    fn write(
        &self,
        session_id: &str,
        path: &str,
        content: &[u8],
    ) -> Result<ArtifactRef, HarnessError>;

    /// Read a session-relative path written by [`ArtifactStore::write`].
    fn read(&self, session_id: &str, path: &str) -> Result<Vec<u8>, HarnessError>;

    /// Every file under the session directory, sorted by relative path.
    fn list(&self, session_id: &str) -> Result<Vec<ArtifactRef>, HarnessError>;
}

/// Reject absolute paths and `..` so a model-supplied path cannot leave the
/// session directory.
fn relative_path(path: &str) -> Result<PathBuf, HarnessError> {
    if path.is_empty() || path.contains('\0') || Path::new(path).is_absolute() {
        return Err(HarnessError::Artifacts(format!(
            "artifact path must be relative: {path}"
        )));
    }
    let rel = Path::new(path);
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(HarnessError::Artifacts(format!(
            "artifact path escapes the session dir: {path}"
        )));
    }
    Ok(rel.to_path_buf())
}

/// `artifacts/{session}/` on the host filesystem.
#[derive(Debug, Clone)]
pub struct FsArtifactStore {
    root: PathBuf,
}

impl FsArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(sanitize(session_id))
    }
}

/// Sanitize a name for use as a filesystem component.
fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "session".to_string()
    } else {
        cleaned
    }
}

impl ArtifactStore for FsArtifactStore {
    fn write_tool_output(
        &self,
        session_id: &str,
        tool_use_id: &str,
        content: &str,
    ) -> Result<String, HarnessError> {
        let dir = self.session_dir(session_id).join("tool-outputs");
        std::fs::create_dir_all(&dir)?;
        let file = format!("{}.txt", sanitize(tool_use_id));
        std::fs::write(dir.join(&file), content)?;
        Ok(format!("tool-outputs/{file}"))
    }

    fn read_tool_output(
        &self,
        session_id: &str,
        rel_path: &str,
    ) -> Result<Option<String>, HarnessError> {
        let p = self.session_dir(session_id).join(rel_path);
        match std::fs::read_to_string(&p) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn append_scratchpad(&self, session_id: &str, line: &str) -> Result<(), HarnessError> {
        use std::io::Write;
        let dir = self.session_dir(session_id);
        std::fs::create_dir_all(&dir)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("scratchpad.md"))?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    fn scratchpad_tail(
        &self,
        session_id: &str,
        max_chars: usize,
    ) -> Result<Option<String>, HarnessError> {
        let p = self.session_dir(session_id).join("scratchpad.md");
        let content = match std::fs::read_to_string(&p) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let tail: String = content
            .chars()
            .rev()
            .take(max_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Ok(Some(tail))
    }

    fn scratchpad_path(&self, session_id: &str) -> String {
        self.session_dir(session_id)
            .join("scratchpad.md")
            .display()
            .to_string()
    }

    fn write(
        &self,
        session_id: &str,
        path: &str,
        content: &[u8],
    ) -> Result<ArtifactRef, HarnessError> {
        let rel = relative_path(path)?;
        let full = self.session_dir(session_id).join(&rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, content)?;
        Ok(ArtifactRef {
            path: rel.display().to_string(),
            description: rel.display().to_string(),
        })
    }

    fn read(&self, session_id: &str, path: &str) -> Result<Vec<u8>, HarnessError> {
        let full = self.session_dir(session_id).join(relative_path(path)?);
        std::fs::read(&full).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::Artifacts(format!("artifact not found: {path}"))
            } else {
                e.into()
            }
        })
    }

    fn list(&self, session_id: &str) -> Result<Vec<ArtifactRef>, HarnessError> {
        let root = self.session_dir(session_id);
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut refs = Vec::new();
        for entry in walkdir::WalkDir::new(&root) {
            let entry = entry.map_err(|e| HarnessError::Artifacts(e.to_string()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            refs.push(ArtifactRef {
                path: rel.clone(),
                description: rel,
            });
        }
        refs.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(refs)
    }
}

/// Delete files under `dir` whose modified time is older than `max_age`
/// relative to `now`. Returns how many files were removed.
pub fn cleanup_artifacts(
    dir: &Path,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) -> Result<usize, HarnessError> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let modified = entry
            .metadata()
            .map_err(|e| HarnessError::Artifacts(e.to_string()))?
            .modified()
            .map_err(|e| HarnessError::Artifacts(e.to_string()))?;
        if now.duration_since(modified).unwrap_or_default() > max_age {
            std::fs::remove_file(entry.path())
                .map_err(|e| HarnessError::Artifacts(e.to_string()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Convenience for tests.
pub fn shared_fs_store(root: impl Into<PathBuf>) -> Arc<dyn ArtifactStore> {
    Arc::new(FsArtifactStore::new(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_write_read_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsArtifactStore::new(tmp.path());
        let wrote = store.write("sess", "reports/s1.md", b"step one").unwrap();
        assert_eq!(wrote.path, "reports/s1.md");
        assert_eq!(store.read("sess", "reports/s1.md").unwrap(), b"step one");
        store.write("sess", "handoff.json", b"{}").unwrap();
        let listed = store.list("sess").unwrap();
        let paths: Vec<&str> = listed.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["handoff.json", "reports/s1.md"]);
        assert!(store.write("sess", "../escape.txt", b"no").is_err());
    }

    #[test]
    fn cleanup_removes_files_older_than_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("old.txt"), b"x").unwrap();
        let now = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        let removed =
            cleanup_artifacts(tmp.path(), std::time::Duration::from_secs(1), now).unwrap();
        assert_eq!(removed, 1);
        assert!(!tmp.path().join("old.txt").exists());

        std::fs::write(tmp.path().join("fresh.txt"), b"y").unwrap();
        let kept = cleanup_artifacts(
            tmp.path(),
            std::time::Duration::from_secs(86_400),
            std::time::SystemTime::now(),
        )
        .unwrap();
        assert_eq!(kept, 0);
        assert!(tmp.path().join("fresh.txt").exists());
    }
}
