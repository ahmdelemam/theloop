//! `LocalFsSandboxBackend`: dev/test fallback running directly on the host
//! filesystem under a workspace root (phase-02 plan).
//!
//! Path-traversal (`..` above the root) and symlink-escape checks apply to
//! every `read_file`/`write_file`/`exec` workdir. What a *command inside*
//! `exec` does is not constrained (the Docker container is the real security
//! boundary, spec §13) — this backend exists for tests and CI without Docker.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use crate::backend::{
    ExecResult, ExecSpec, SandboxBackend, SandboxCreateOptions, SandboxError, SandboxHandle,
};

/// Local filesystem backend. `root` is the artifacts base dir; each session
/// gets `root/{session_id}/workspace` unless `workspace_mount` overrides it
/// (tests use a tempdir).
#[derive(Debug, Clone)]
pub struct LocalFsSandboxBackend {
    root: PathBuf,
}

/// Lexically normalize a path (resolve `.` and `..` without touching the fs).
fn normalize_lexically(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a path inside `root`, rejecting `..` traversal and symlink
/// escapes. Relative paths join the root; absolute paths are treated as
/// host-absolute and must land under the root (the local-fs root IS the
/// sandbox boundary).
fn resolve_inside(root: &Path, path: &str) -> Result<PathBuf, SandboxError> {
    if path.contains('\0') {
        return Err(SandboxError::Traversal("path contains a NUL byte".into()));
    }
    let p = Path::new(path);
    if p.as_os_str().is_empty() {
        return Err(SandboxError::Traversal("empty path".into()));
    }
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let candidate = normalize_lexically(&candidate);
    // Canonicalize the nearest existing ancestor to catch symlink escapes.
    let mut ancestor = candidate.clone();
    while !ancestor.exists() && ancestor.pop() {}
    let canonical_ancestor = std::fs::canonicalize(&ancestor).map_err(SandboxError::Io)?;
    let canonical_root = std::fs::canonicalize(root).map_err(|e| {
        SandboxError::Io(std::io::Error::new(
            e.kind(),
            format!("sandbox root {}: {e}", root.display()),
        ))
    })?;
    let tail = candidate
        .strip_prefix(&ancestor)
        .unwrap_or_else(|_| Path::new(""))
        .to_path_buf();
    let resolved = if tail.as_os_str().is_empty() {
        canonical_ancestor
    } else {
        canonical_ancestor.join(tail)
    };
    if !resolved.starts_with(&canonical_root) {
        return Err(SandboxError::Traversal(format!(
            "{path:?} resolves outside the sandbox root"
        )));
    }
    Ok(resolved)
}

impl LocalFsSandboxBackend {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

async fn exec_timeout(mut cmd: Command, timeout: Duration) -> Result<ExecResult, SandboxError> {
    match tokio::time::timeout(timeout, cmd.kill_on_drop(true).output()).await {
        Err(_) => Err(SandboxError::Timeout(format!("{}", timeout.as_secs()))),
        Ok(Err(e)) => Err(SandboxError::Io(e)),
        Ok(Ok(out)) => Ok(ExecResult {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: out.stdout,
            stderr: out.stderr,
        }),
    }
}

#[async_trait]
impl SandboxBackend for LocalFsSandboxBackend {
    fn id(&self) -> &str {
        "local_fs"
    }

    async fn create(&self, opts: SandboxCreateOptions) -> Result<SandboxHandle, SandboxError> {
        // Default workspace: `{artifacts}/{session_id}/workspace` (plan rule);
        // tests override with a tempdir via workspace_mount.
        let workspace = if opts.workspace_mount.as_os_str() != "artifacts" {
            opts.workspace_mount
        } else {
            self.root.join(&opts.session_id).join("workspace")
        };
        tokio::fs::create_dir_all(&workspace).await?;
        Ok(SandboxHandle {
            backend: self.id().to_string(),
            id: opts.session_id.clone(),
            name: opts.session_id.clone(),
            session_id: opts.session_id,
            agent_id: opts.agent_id,
            workspace: workspace.display().to_string(),
        })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        spec: ExecSpec,
    ) -> Result<ExecResult, SandboxError> {
        let root = PathBuf::from(&handle.workspace);
        let cwd = match &spec.workdir {
            Some(w) => resolve_inside(&root, w)?,
            None => root.clone(),
        };
        let (program, args) = match spec.cmd.split_first() {
            Some((p, rest)) => (p.clone(), rest.to_vec()),
            None => return Err(SandboxError::Other("empty command".into())),
        };
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&cwd)
            .envs(spec.env.iter())
            .kill_on_drop(true);
        exec_timeout(cmd, spec.timeout).await
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError> {
        let root = PathBuf::from(&handle.workspace);
        let resolved = resolve_inside(&root, path)?;
        tokio::fs::read(&resolved).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SandboxError::NotFound(format!("{path}: no such file"))
            } else {
                SandboxError::Io(e)
            }
        })
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        content: &[u8],
    ) -> Result<(), SandboxError> {
        let root = PathBuf::from(&handle.workspace);
        let resolved = resolve_inside(&root, path)?;
        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&resolved, content).await?;
        Ok(())
    }

    async fn destroy(&self, _handle: &SandboxHandle) -> Result<(), SandboxError> {
        // Nothing to tear down; workspace files belong to the test tempdir.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_fs_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = LocalFsSandboxBackend::new(tmp.path().join("artifacts"));
        let opts = SandboxCreateOptions::new("sess-1", "unused").with_workspace_mount(
            tmp.path()
                .join("artifacts")
                .join("sess-1")
                .join("workspace"),
        );
        let handle = backend.create(opts).await.unwrap();

        // `..` traversal must be rejected.
        let err = backend
            .read_file(&handle, "../../../etc/passwd")
            .await
            .unwrap_err();
        assert!(
            matches!(err, SandboxError::Traversal(_)),
            "expected Traversal, got {err:?}"
        );

        // Absolute path outside the root must be rejected.
        let err = backend.read_file(&handle, "/etc/passwd").await.unwrap_err();
        assert!(
            matches!(err, SandboxError::Traversal(_)),
            "expected Traversal, got {err:?}"
        );

        // Symlink escape must be rejected.
        let outside = tmp.path().join("secret.txt");
        std::fs::write(&outside, "secret").unwrap();
        let workspace = PathBuf::from(&handle.workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("link.txt")).unwrap();
        let err = backend.read_file(&handle, "link.txt").await.unwrap_err();
        assert!(
            matches!(err, SandboxError::Traversal(_)),
            "expected symlink escape to be rejected, got {err:?}"
        );

        // Writing through a symlink escape must also be rejected.
        let err = backend
            .write_file(&handle, "link.txt", b"pwned")
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Traversal(_)));

        // Normal writes/reads work, parents created on demand.
        backend
            .write_file(&handle, "sub/dir/hello.txt", b"hi")
            .await
            .unwrap();
        assert_eq!(
            backend
                .read_file(&handle, "sub/dir/hello.txt")
                .await
                .unwrap(),
            b"hi"
        );
    }

    #[tokio::test]
    async fn local_fs_exec_runs_in_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = LocalFsSandboxBackend::new(tmp.path().join("artifacts"));
        let handle = backend
            .create(
                SandboxCreateOptions::new("sess-2", "unused").with_workspace_mount(
                    tmp.path()
                        .join("artifacts")
                        .join("sess-2")
                        .join("workspace"),
                ),
            )
            .await
            .unwrap();
        backend
            .write_file(&handle, "data.txt", b"42")
            .await
            .unwrap();

        let res = backend
            .exec(
                &handle,
                ExecSpec::shell("cat data.txt").with_timeout(Duration::from_secs(10)),
            )
            .await
            .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&res.stdout), "42");

        let res = backend
            .exec(
                &handle,
                ExecSpec::shell("exit 3").with_timeout(Duration::from_secs(10)),
            )
            .await
            .unwrap();
        assert_eq!(res.exit_code, 3);

        // Exec timeout is enforced.
        let res = backend
            .exec(
                &handle,
                ExecSpec::shell("sleep 30").with_timeout(Duration::from_millis(300)),
            )
            .await
            .unwrap_err();
        assert!(matches!(res, SandboxError::Timeout(_)));

        // workdir traversal is rejected.
        let res = backend
            .exec(
                &handle,
                ExecSpec::shell("true")
                    .with_workdir("../../")
                    .with_timeout(Duration::from_secs(5)),
            )
            .await
            .unwrap_err();
        assert!(matches!(res, SandboxError::Traversal(_)));
    }
}
