//! `SandboxBackend` port + canonical sandbox types
//! (architecture-extensibility.md §Sandbox backend abstraction).
//!
//! Methods map 1:1 to tools: `shell` → [`SandboxBackend::exec`];
//! `read_file`/`write_file` → [`SandboxBackend::read_file`] /
//! [`SandboxBackend::write_file`]. Tools never touch the Docker API directly.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use the_loop_types::SandboxHandleWire;

/// What kind of network the sandbox gets (agent-loop-spec §13: sandbox network
/// defaults to none; egress only via allowlist proxy when a task needs it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxNetwork {
    /// No network at all (`network_mode: none`).
    Isolated,
    /// Docker bridge network.
    Bridge,
}

/// Handle to a created sandbox; persisted in session state so Restate replays
/// re-attach to the same container (spec §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxHandle {
    /// Backend that owns this handle ("docker" | "local_fs").
    pub backend: String,
    /// Backend-specific id: docker container id; local_fs session id.
    pub id: String,
    /// Deterministic name: `tl-{session_id}-{agent_id}` (docker) or session id.
    pub name: String,
    pub session_id: String,
    pub agent_id: Option<String>,
    /// Workspace location: `/workspace` inside a container; host dir for local_fs.
    pub workspace: String,
}

impl From<SandboxHandle> for SandboxHandleWire {
    fn from(h: SandboxHandle) -> Self {
        Self {
            backend: h.backend,
            id: h.id,
            name: h.name,
            session_id: h.session_id,
            agent_id: h.agent_id,
            workspace: h.workspace,
        }
    }
}

impl From<SandboxHandleWire> for SandboxHandle {
    fn from(h: SandboxHandleWire) -> Self {
        Self {
            backend: h.backend,
            id: h.id,
            name: h.name,
            session_id: h.session_id,
            agent_id: h.agent_id,
            workspace: h.workspace,
        }
    }
}

/// Options for [`SandboxBackend::create`].
#[derive(Debug, Clone)]
pub struct SandboxCreateOptions {
    pub session_id: String,
    pub agent_id: Option<String>,
    /// Container image (docker) — configurable; tests may pass their own.
    pub image: String,
    /// Local-fs backend root: `artifacts/{session_id}/workspace` on host.
    pub workspace_mount: PathBuf,
    pub env: BTreeMap<String, String>,
    pub network: SandboxNetwork,
    pub memory_limit_mb: Option<i64>,
    pub cpu_quota: Option<i64>,
}

impl SandboxCreateOptions {
    pub fn new(session_id: impl Into<String>, image: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            agent_id: None,
            image: image.into(),
            workspace_mount: PathBuf::from("artifacts"),
            env: BTreeMap::new(),
            network: SandboxNetwork::Isolated,
            memory_limit_mb: None,
            cpu_quota: None,
        }
    }

    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    pub fn with_workspace_mount(mut self, p: impl Into<PathBuf>) -> Self {
        self.workspace_mount = p.into();
        self
    }
}

/// One command execution inside the sandbox.
#[derive(Debug, Clone)]
pub struct ExecSpec {
    /// argv; the backend joins them without a host-side shell. Use
    /// `["sh", "-c", "<cmd>"]` for shell features.
    pub cmd: Vec<String>,
    pub workdir: Option<String>,
    pub timeout: Duration,
    pub env: BTreeMap<String, String>,
}

impl ExecSpec {
    pub fn new(cmd: Vec<String>) -> Self {
        Self {
            cmd,
            workdir: None,
            timeout: Duration::from_secs(120),
            env: BTreeMap::new(),
        }
    }

    pub fn shell(command: impl Into<String>) -> Self {
        Self::new(vec!["sh".into(), "-c".into(), command.into()])
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    pub fn with_workdir(mut self, w: impl Into<String>) -> Self {
        self.workdir = Some(w.into());
        self
    }
}

/// Result of [`SandboxBackend::exec`]. A non-zero exit code is a *normal*
/// result (the shell tool renders it), not an error (spec §5.5).
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecResult {
    pub fn combined_output(&self) -> Vec<u8> {
        let mut out = self.stdout.clone();
        if !self.stderr.is_empty() {
            out.extend_from_slice(b"\n[stderr]\n");
            out.extend_from_slice(&self.stderr);
        }
        out
    }
}

/// Sandbox failures. [`SandboxError::NotFound`] doubles as "path not found" so
/// tools can render it as a recoverable, model-visible error.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("docker: {0}")]
    Docker(#[from] bollard::errors::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not found: {0}")]
    NotFound(String),
    /// Path traversal / symlink escape attempt outside the sandbox root.
    #[error("path escapes sandbox: {0}")]
    Traversal(String),
    #[error("timed out after {0}s")]
    Timeout(String),
    #[error("config: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

/// Port for sandboxed execution (architecture-extensibility.md). One backend
/// implementation per isolation runtime; configuration selects it at startup.
#[async_trait]
pub trait SandboxBackend: Send + Sync + Debug {
    /// Stable backend id: `"docker"` | `"local_fs"` | …
    fn id(&self) -> &str;

    /// Get-or-create the sandbox for a session. Implementations MUST be
    /// idempotent for the same (session_id, agent_id): Docker uses the
    /// deterministic name `tl-{session_id}-{agent_id}` (spec §8).
    async fn create(&self, opts: SandboxCreateOptions) -> Result<SandboxHandle, SandboxError>;

    /// Run one command, honoring `spec.timeout` (per-call timeout).
    async fn exec(
        &self,
        handle: &SandboxHandle,
        spec: ExecSpec,
    ) -> Result<ExecResult, SandboxError>;

    /// Read a file inside the sandbox workspace (workspace-relative or
    /// sandbox-absolute path).
    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError>;

    /// Write a file inside the sandbox workspace, creating parents.
    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        content: &[u8],
    ) -> Result<(), SandboxError>;

    /// Tear down the sandbox. Idempotent: destroying a missing sandbox is a
    /// success (spec §8).
    async fn destroy(&self, handle: &SandboxHandle) -> Result<(), SandboxError>;
}

/// Sanitize a string for use in a docker name / volume name.
pub(crate) fn sanitize_name(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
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

/// Deterministic container name: `tl-{session_id}-{agent_id}` (plan rule).
pub(crate) fn container_name(session_id: &str, agent_id: Option<&str>) -> String {
    let agent = agent_id.unwrap_or("main");
    format!("tl-{}-{}", sanitize_name(session_id), sanitize_name(agent))
}

/// Deterministic workspace volume name (plan rule).
pub(crate) fn volume_name(session_id: &str) -> String {
    format!("tl-ws-{}", sanitize_name(session_id))
}
