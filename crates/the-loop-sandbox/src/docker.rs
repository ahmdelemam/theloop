//! `DockerSandboxBackend`: default backend — one Docker container per session
//! via the [bollard] HTTP API (phase-02 plan, architecture-extensibility.md).
//!
//! Hardening (phase-02 plan "Docker backend implementation rules"):
//! - deterministic container name `tl-{session_id}-{agent_id}`, get-or-create
//!   semantics — safe to re-run after a crash (spec §8);
//! - workspace in a named volume `tl-ws-{session_id}`, never a host bind mount;
//! - read-only root fs, writable `/workspace` + `/tmp` (tmpfs), `--cap-drop=ALL`,
//!   `--security-opt no-new-privileges`, non-root user, pids limit;
//! - per-call exec timeout;
//! - network: `none` by default (`SandboxNetwork::Isolated`), spec §13;
//! - labels `the-loop.session=<id>` for the Phase 8 reaper.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bollard::Docker;
use bollard::container::{
    Config as ContainerConfig, CreateContainerOptions, DownloadFromContainerOptions,
    InspectContainerOptions, ListContainersOptions, LogOutput, RemoveContainerOptions,
    StartContainerOptions, UploadToContainerOptions,
};
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::image::CreateImageOptions;
use bollard::models::{HostConfig, Mount, MountTypeEnum};
use bollard::volume::CreateVolumeOptions;
use bytes::Bytes;
use futures_util::TryStreamExt;

use crate::backend::{
    ExecResult, ExecSpec, SandboxBackend, SandboxCreateOptions, SandboxError, SandboxHandle,
    SandboxNetwork, container_name, volume_name,
};

/// Non-root user inside the sandbox container.
const SANDBOX_USER: &str = "1000:1000";

fn status_code(e: &bollard::errors::Error) -> Option<u16> {
    match e {
        bollard::errors::Error::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

fn is_404(e: &bollard::errors::Error) -> bool {
    status_code(e) == Some(404)
}

fn is_conflict(e: &bollard::errors::Error) -> bool {
    matches!(status_code(e), Some(409))
}

/// Docker API client backend.
pub struct DockerSandboxBackend {
    docker: Docker,
}

impl fmt::Debug for DockerSandboxBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DockerSandboxBackend")
            .finish_non_exhaustive()
    }
}

impl DockerSandboxBackend {
    /// Connect to a docker daemon over a unix socket (or DOCKER_HOST url).
    pub fn connect(socket: &str) -> Result<Self, SandboxError> {
        let docker = Docker::connect_with_socket(socket, 120, bollard::API_DEFAULT_VERSION)
            .map_err(SandboxError::Docker)?;
        Ok(Self { docker })
    }

    /// Connect using `DOCKER_HOST` when set, else the default socket.
    pub fn connect_from_env() -> Result<Self, SandboxError> {
        let socket = std::env::var("DOCKER_HOST")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unix:///var/run/docker.sock".to_string());
        Self::connect(&socket)
    }

    /// Daemon ping — used by tests to gate docker integration tests.
    pub async fn ping(&self) -> Result<(), SandboxError> {
        self.docker
            .ping()
            .await
            .map(|_| ())
            .map_err(SandboxError::Docker)
    }

    /// Ids of containers matching `name` (used by tests and the Phase 8 reaper).
    pub async fn containers_with_name(&self, name: &str) -> Result<Vec<String>, SandboxError> {
        let mut filters = HashMap::new();
        filters.insert("name".to_string(), vec![name.to_string()]);
        let listed = self
            .docker
            .list_containers::<String>(Some(ListContainersOptions {
                all: true,
                filters,
                ..Default::default()
            }))
            .await?;
        Ok(listed.into_iter().filter_map(|c| c.id).collect())
    }

    fn handle(
        &self,
        session_id: &str,
        agent_id: &Option<String>,
        container_id: Option<&str>,
    ) -> SandboxHandle {
        SandboxHandle {
            backend: self.id().to_string(),
            id: container_id.unwrap_or("").to_string(),
            name: container_name(session_id, agent_id.as_deref()),
            session_id: session_id.to_string(),
            agent_id: agent_id.clone(),
            workspace: "/workspace".to_string(),
        }
    }

    /// Get-or-create semantics: an existing container with the deterministic
    /// name is reused (spec §8).
    async fn ensure_container(
        &self,
        opts: &SandboxCreateOptions,
    ) -> Result<SandboxHandle, SandboxError> {
        let name = container_name(&opts.session_id, opts.agent_id.as_deref());
        if let Ok(inspect) = self
            .docker
            .inspect_container(&name, None::<InspectContainerOptions>)
            .await
        {
            return Ok(self.handle(&opts.session_id, &opts.agent_id, inspect.id.as_deref()));
        }

        self.ensure_image(&opts.image).await?;
        self.ensure_volume(&opts.session_id).await?;

        let mut labels = HashMap::new();
        labels.insert("the-loop.session".to_string(), opts.session_id.clone());

        let network_mode = match opts.network {
            SandboxNetwork::Isolated => "none",
            SandboxNetwork::Bridge => "bridge",
        };

        let mut tmpfs = HashMap::new();
        tmpfs.insert("/tmp".to_string(), "rw,size=64m,mode=1777".to_string());

        let host_config = HostConfig {
            readonly_rootfs: Some(true),
            mounts: Some(vec![Mount {
                target: Some("/workspace".to_string()),
                source: Some(volume_name(&opts.session_id)),
                typ: Some(MountTypeEnum::VOLUME),
                read_only: Some(false),
                ..Default::default()
            }]),
            tmpfs: Some(tmpfs),
            cap_drop: Some(vec!["ALL".to_string()]),
            security_opt: Some(vec!["no-new-privileges".to_string()]),
            pids_limit: Some(512),
            network_mode: Some(network_mode.to_string()),
            memory: opts.memory_limit_mb.map(|m| m * 1024 * 1024),
            cpu_quota: opts.cpu_quota,
            ..Default::default()
        };

        let config = ContainerConfig::<String> {
            image: Some(opts.image.clone()),
            cmd: Some(vec!["sleep".to_string(), "infinity".to_string()]),
            env: Some(
                opts.env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>(),
            ),
            working_dir: Some("/workspace".to_string()),
            user: Some(SANDBOX_USER.to_string()),
            labels: Some(labels),
            host_config: Some(host_config),
            tty: Some(false),
            ..Default::default()
        };

        let create = self
            .docker
            .create_container::<String, String>(
                Some(CreateContainerOptions {
                    name: name.clone(),
                    platform: None,
                }),
                config,
            )
            .await;
        let container_id = match create {
            Ok(resp) => resp.id,
            Err(e) if is_conflict(&e) => {
                // Lost a race or replayed create: reuse the existing container.
                let inspect = self
                    .docker
                    .inspect_container(&name, None::<InspectContainerOptions>)
                    .await?;
                return Ok(self.handle(&opts.session_id, &opts.agent_id, inspect.id.as_deref()));
            }
            Err(e) => return Err(e.into()),
        };

        // Start (idempotent: already-started surfaces as 304/conflict).
        match self
            .docker
            .start_container::<String>(&name, None::<StartContainerOptions<String>>)
            .await
        {
            Ok(_) => {}
            Err(e) if is_conflict(&e) || status_code(&e) == Some(304) => {}
            Err(e) => return Err(e.into()),
        }

        self.wait_until_running(&name).await?;
        // The named volume starts root-owned; hand it to the sandbox user.
        self.exec_as(
            &name,
            vec![
                "chown".to_string(),
                "-R".to_string(),
                SANDBOX_USER.to_string(),
                "/workspace".to_string(),
            ],
            Some("root".to_string()),
            Duration::from_secs(60),
        )
        .await?;

        Ok(self.handle(&opts.session_id, &opts.agent_id, Some(&container_id)))
    }

    async fn ensure_image(&self, image: &str) -> Result<(), SandboxError> {
        match self.docker.inspect_image(image).await {
            Ok(_) => Ok(()),
            Err(e) if is_404(&e) => {
                let stream = self.docker.create_image::<String>(
                    Some(CreateImageOptions {
                        from_image: image.to_string(),
                        ..Default::default()
                    }),
                    None,
                    None,
                );
                let mut stream = stream;
                while (stream.try_next().await?).is_some() {}
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn ensure_volume(&self, session_id: &str) -> Result<(), SandboxError> {
        let mut labels = HashMap::new();
        labels.insert("the-loop.session".to_string(), session_id.to_string());
        match self
            .docker
            .create_volume::<String>(CreateVolumeOptions {
                name: volume_name(session_id),
                driver: "local".to_string(),
                labels,
                driver_opts: HashMap::new(),
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if is_conflict(&e) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn wait_until_running(&self, name: &str) -> Result<(), SandboxError> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let inspect = self
                .docker
                .inspect_container(name, None::<InspectContainerOptions>)
                .await?;
            if inspect
                .state
                .as_ref()
                .and_then(|s| s.running)
                .unwrap_or(false)
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(SandboxError::Config(format!(
                    "container {name} did not reach running state within 60s"
                )));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Execute a command, optionally as a different container user.
    async fn exec_as(
        &self,
        container: &str,
        cmd: Vec<String>,
        user: Option<String>,
        timeout: Duration,
    ) -> Result<ExecResult, SandboxError> {
        tokio::time::timeout(timeout, self.exec_inner(container, cmd, None, None, user))
            .await
            .map_err(|_| SandboxError::Timeout(format!("{}", timeout.as_secs())))?
    }

    async fn exec_inner(
        &self,
        container: &str,
        cmd: Vec<String>,
        workdir: Option<String>,
        env: Option<Vec<String>>,
        user: Option<String>,
    ) -> Result<ExecResult, SandboxError> {
        let create = self
            .docker
            .create_exec::<String>(
                container,
                CreateExecOptions {
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    attach_stdin: Some(false),
                    tty: Some(false),
                    cmd: Some(cmd),
                    working_dir: workdir,
                    env,
                    user,
                    ..Default::default()
                },
            )
            .await?;
        let started = self
            .docker
            .start_exec(&create.id, None::<StartExecOptions>)
            .await?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        if let StartExecResults::Attached { mut output, .. } = started {
            while let Some(item) = output.try_next().await? {
                match item {
                    LogOutput::StdOut { message } => stdout.extend_from_slice(&message),
                    LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
                    LogOutput::StdIn { message } | LogOutput::Console { message } => {
                        stdout.extend_from_slice(&message)
                    }
                }
            }
        }
        let inspect = self.docker.inspect_exec(&create.id).await?;
        Ok(ExecResult {
            exit_code: inspect.exit_code.unwrap_or(-1) as i32,
            stdout,
            stderr,
        })
    }

    /// Resolve a workspace-relative path to an absolute path inside the container.
    fn inside(&self, workdir: Option<&str>) -> Option<String> {
        workdir.map(|w| {
            if w.starts_with('/') {
                w.to_string()
            } else {
                format!("/workspace/{w}")
            }
        })
    }
}

#[async_trait]
impl SandboxBackend for DockerSandboxBackend {
    fn id(&self) -> &str {
        "docker"
    }

    async fn create(&self, opts: SandboxCreateOptions) -> Result<SandboxHandle, SandboxError> {
        self.ensure_container(&opts).await
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        spec: ExecSpec,
    ) -> Result<ExecResult, SandboxError> {
        let env = if spec.env.is_empty() {
            None
        } else {
            Some(
                spec.env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>(),
            )
        };
        tokio::time::timeout(
            spec.timeout,
            self.exec_inner(
                &handle.name,
                spec.cmd,
                self.inside(spec.workdir.as_deref()),
                env,
                None,
            ),
        )
        .await
        .map_err(|_| SandboxError::Timeout(format!("{}", spec.timeout.as_secs())))?
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError> {
        if path.contains('\0') {
            return Err(SandboxError::Traversal("path contains a NUL byte".into()));
        }
        let abs = self
            .inside(Some(path))
            .ok_or_else(|| SandboxError::Traversal("empty path".into()))?;
        let mut stream = self.docker.download_from_container::<String>(
            &handle.name,
            Some(DownloadFromContainerOptions { path: abs.clone() }),
        );
        let mut tar_bytes: Vec<u8> = Vec::new();
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => tar_bytes.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(e) if is_404(&e) => {
                    return Err(SandboxError::NotFound(format!("{path}: no such file")));
                }
                Err(e) => return Err(e.into()),
            }
        }
        // The archive holds the file under its basename; return that entry.
        let basename = Path::new(&abs)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut archive = tar::Archive::new(tar_bytes.as_slice());
        let entries = archive.entries().map_err(SandboxError::Io)?;
        for entry in entries {
            let mut entry = entry.map_err(SandboxError::Io)?;
            let p = entry.path().map_err(SandboxError::Io)?.into_owned();
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if name == basename {
                let mut out = Vec::new();
                io::copy(&mut entry, &mut out).map_err(SandboxError::Io)?;
                return Ok(out);
            }
        }
        Err(SandboxError::NotFound(format!("{path}: no such file")))
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        content: &[u8],
    ) -> Result<(), SandboxError> {
        if path.contains('\0') {
            return Err(SandboxError::Traversal("path contains a NUL byte".into()));
        }
        let rel = path.strip_prefix('/').unwrap_or(path);
        let mut tar_bytes: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            // Ensure parent directories exist inside the tar.
            let mut current = PathBuf::new();
            if let Some(parent) = Path::new(rel).parent() {
                for comp in parent.components() {
                    current.push(comp.as_os_str());
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_mode(0o755);
                    header.set_size(0);
                    header.set_path(&current).map_err(SandboxError::Io)?;
                    header.set_cksum();
                    builder
                        .append(&header, io::empty())
                        .map_err(SandboxError::Io)?;
                }
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            header.set_size(content.len() as u64);
            header.set_path(rel).map_err(SandboxError::Io)?;
            header.set_cksum();
            builder.append(&header, content).map_err(SandboxError::Io)?;
            builder.finish().map_err(SandboxError::Io)?;
        }
        self.docker
            .upload_to_container::<String>(
                &handle.name,
                Some(UploadToContainerOptions {
                    path: "/workspace".to_string(),
                    ..Default::default()
                }),
                Bytes::from(tar_bytes),
            )
            .await?;
        // Files extracted by the daemon are root-owned; give them to the
        // sandbox user so the shell can modify them.
        self.exec_as(
            &handle.name,
            vec![
                "chown".to_string(),
                "-R".to_string(),
                SANDBOX_USER.to_string(),
                "/workspace".to_string(),
            ],
            Some("root".to_string()),
            Duration::from_secs(60),
        )
        .await?;
        Ok(())
    }

    async fn destroy(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        match self
            .docker
            .remove_container(
                &handle.name,
                Some(RemoveContainerOptions {
                    v: false,
                    force: true,
                    link: false,
                }),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if is_404(&e) || is_conflict(&e) => Ok(()), // idempotent (spec §8)
            Err(e) => Err(e.into()),
        }
        // The workspace volume is kept: session state survives container
        // restarts; the Phase 8 reaper deletes orphan volumes.
    }
}
