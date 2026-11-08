//! Config-driven backend selection (`config/sandbox.yaml`, phase-02 plan).

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;

use crate::backend::{SandboxBackend, SandboxError, SandboxNetwork};
use crate::docker::DockerSandboxBackend;
use crate::local_fs::LocalFsSandboxBackend;

/// `config/sandbox.yaml` (architecture-extensibility.md).
#[derive(Debug, Clone, Deserialize)]
pub struct SandboxConfig {
    /// `docker` | `local_fs` | (v2: `kubernetes`).
    pub backend: String,
    #[serde(default)]
    pub docker: DockerSandboxConfig,
    #[serde(default)]
    pub local_fs: LocalFsSandboxConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DockerSandboxConfig {
    #[serde(default = "default_sandbox_image")]
    pub image: String,
    /// `isolated` | `bridge`.
    #[serde(default = "default_network")]
    pub network: String,
    #[serde(default)]
    pub memory_limit_mb: Option<i64>,
    #[serde(default)]
    pub cpu_quota: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LocalFsSandboxConfig {
    #[serde(default = "default_local_fs_root")]
    pub root: PathBuf,
}

fn default_sandbox_image() -> String {
    "ghcr.io/ahmdelemam/the-loop-sandbox:latest".to_string()
}

fn default_network() -> String {
    "isolated".to_string()
}

fn default_local_fs_root() -> PathBuf {
    PathBuf::from("./artifacts")
}

impl DockerSandboxConfig {
    pub fn network(&self) -> SandboxNetwork {
        match self.network.as_str() {
            "bridge" => SandboxNetwork::Bridge,
            _ => SandboxNetwork::Isolated,
        }
    }
}

/// Build the backend selected by `config/sandbox.yaml`.
pub fn build_sandbox_backend(
    config: &SandboxConfig,
) -> Result<Arc<dyn SandboxBackend>, SandboxError> {
    match config.backend.as_str() {
        "docker" => Ok(Arc::new(DockerSandboxBackend::connect_from_env()?)),
        "local_fs" => Ok(Arc::new(LocalFsSandboxBackend::new(
            config.local_fs.root.clone(),
        ))),
        other => Err(SandboxError::Config(format!(
            "unknown sandbox backend `{other}` (expected docker | local_fs)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sandbox_config() {
        let cfg: SandboxConfig = serde_yaml::from_str(
            "backend: docker\ndocker:\n  image: debian:bookworm-slim\n  network: isolated\n",
        )
        .unwrap();
        assert_eq!(cfg.backend, "docker");
        assert_eq!(cfg.docker.image, "debian:bookworm-slim");
        assert_eq!(cfg.docker.network(), SandboxNetwork::Isolated);
    }

    #[test]
    fn unknown_backend_is_rejected() {
        let cfg: SandboxConfig = serde_yaml::from_str("backend: kubernetes\n").unwrap();
        let err = build_sandbox_backend(&cfg).unwrap_err();
        assert!(err.to_string().contains("unknown sandbox backend"));
    }
}
