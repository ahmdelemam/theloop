//! Artifact storage: spilling large tool outputs and scratchpads to
//! `artifacts/{session}/` (spec §5.4, phase-02 stage 3).

use std::path::PathBuf;
use std::sync::Arc;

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
}

/// Convenience for tests.
pub fn shared_fs_store(root: impl Into<PathBuf>) -> Arc<dyn ArtifactStore> {
    Arc::new(FsArtifactStore::new(root))
}
