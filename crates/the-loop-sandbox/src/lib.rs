//! the-loop-sandbox: pluggable sandboxed execution behind [`SandboxBackend`].
//!
//! - [`DockerSandboxBackend`] — default; real isolation via bollard (Docker
//!   HTTP API), one container per session with a deterministic name
//!   `tl-{session_id}-{agent_id}` (architecture-extensibility.md,
//!   agent-loop-spec §8 get-or-create semantics).
//! - [`LocalFsSandboxBackend`] — dev/test fallback; path-traversal and symlink
//!   escape checks still apply (phase-02 plan).
//!
//! The harness talks to sandboxes exclusively through the trait; tools never
//! touch the Docker API directly (architecture-extensibility.md §Sandbox).

pub mod backend;
pub mod docker;
pub mod factory;
pub mod local_fs;
pub mod path_confine;
pub mod reaper;

pub use backend::{
    ExecResult, ExecSpec, SandboxBackend, SandboxCreateOptions, SandboxError, SandboxHandle,
    SandboxNetwork,
};
pub use docker::DockerSandboxBackend;
pub use factory::{
    DockerSandboxConfig, LocalFsSandboxConfig, SandboxConfig, build_sandbox_backend,
};
pub use local_fs::LocalFsSandboxBackend;
pub use path_confine::{confine_lexical, resolve_host};
pub use reaper::{LabelledSandbox, SessionView, reap_ids, should_reap};
