//! Docker backend integration tests. Require a reachable docker daemon:
//! `DOCKER_HOST` env var when set is authoritative (colima:
//! `unix://$HOME/.colima/default/docker.sock`); otherwise the default socket
//! is tried. When DOCKER_HOST is explicitly set the tests hard-fail on daemon
//! errors instead of skipping.

use std::time::Duration;

use the_loop_sandbox::{
    DockerSandboxBackend, ExecSpec, SandboxBackend, SandboxCreateOptions, SandboxNetwork,
};

fn docker_socket() -> String {
    if let Ok(host) = std::env::var("DOCKER_HOST") {
        if !host.is_empty() {
            return host;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let colima_socket = format!("{home}/.colima/default/docker.sock");
        if std::path::Path::new(&colima_socket).exists() {
            return format!("unix://{colima_socket}");
        }
    }
    "unix:///var/run/docker.sock".to_string()
}

/// Connect; skip (return None) only when no DOCKER_HOST was set and the daemon
/// is unreachable.
async fn connect() -> Option<DockerSandboxBackend> {
    let socket = docker_socket();
    let backend = match DockerSandboxBackend::connect(&socket) {
        Ok(b) => b,
        Err(e) => {
            if std::env::var("DOCKER_HOST").is_ok() {
                panic!("DOCKER_HOST set but docker unreachable at {socket}: {e}");
            }
            eprintln!("docker unavailable ({e}) — skipping docker integration test");
            return None;
        }
    };
    match backend.ping().await {
        Ok(()) => Some(backend),
        Err(e) => {
            if std::env::var("DOCKER_HOST").is_ok() {
                panic!("DOCKER_HOST set but docker ping failed at {socket}: {e}");
            }
            eprintln!("docker unavailable ({e}) — skipping docker integration test");
            None
        }
    }
}

fn opts(session: &str, agent: Option<&str>) -> SandboxCreateOptions {
    let mut o = SandboxCreateOptions::new(session, "debian:bookworm-slim");
    o.agent_id = agent.map(String::from);
    o.network = SandboxNetwork::Isolated;
    o.memory_limit_mb = Some(512);
    o
}

#[tokio::test]
async fn docker_sandbox_exec() {
    let Some(backend) = connect().await else {
        return;
    };
    let handle = backend
        .create(opts("test-exec-1", Some("main")))
        .await
        .unwrap();

    // Basic exec.
    let res = backend
        .exec(
            &handle,
            ExecSpec::shell("echo hello from sandbox").with_timeout(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert_eq!(
        res.exit_code,
        0,
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(String::from_utf8_lossy(&res.stdout).contains("hello from sandbox"));

    // Non-zero exit code is a normal result, not an error.
    let res = backend
        .exec(
            &handle,
            ExecSpec::shell("exit 3").with_timeout(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert_eq!(res.exit_code, 3);

    // Workspace is writable by the non-root user.
    backend
        .write_file(&handle, "hello.txt", b"hi from test")
        .await
        .unwrap();
    let read = backend.read_file(&handle, "hello.txt").await.unwrap();
    assert_eq!(read, b"hi from test");

    // Subdirectory write + read via exec.
    backend
        .write_file(&handle, "nested/dir/file.txt", b"deep")
        .await
        .unwrap();
    let res = backend
        .exec(
            &handle,
            ExecSpec::shell("cat nested/dir/file.txt").with_timeout(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert!(String::from_utf8_lossy(&res.stdout).contains("deep"));

    // Per-call exec timeout: `sleep 30` with a 2s budget must time out.
    let err = backend
        .exec(
            &handle,
            ExecSpec::shell("sleep 30").with_timeout(Duration::from_secs(2)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, the_loop_sandbox::SandboxError::Timeout(_)),
        "expected Timeout, got {err:?}"
    );

    // Root fs is read-only for the sandbox user.
    let res = backend
        .exec(
            &handle,
            ExecSpec::shell("touch /etc/should-not-exist 2>&1; echo rc=$?")
                .with_timeout(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&res.stdout).contains("rc=0"),
        "root fs should be read-only: {}",
        String::from_utf8_lossy(&res.stdout)
    );

    // Container runs as a non-root user.
    let res = backend
        .exec(
            &handle,
            ExecSpec::shell("id -u").with_timeout(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&res.stdout).trim(), "1000");

    // Missing file is NotFound.
    let err = backend.read_file(&handle, "nope.txt").await.unwrap_err();
    assert!(matches!(err, the_loop_sandbox::SandboxError::NotFound(_)));

    backend.destroy(&handle).await.unwrap();
    // destroy is idempotent.
    backend.destroy(&handle).await.unwrap();
}

#[tokio::test]
async fn docker_create_idempotent() {
    let Some(backend) = connect().await else {
        return;
    };
    let h1 = backend
        .create(opts("test-idem-1", Some("main")))
        .await
        .unwrap();
    let h2 = backend
        .create(opts("test-idem-1", Some("main")))
        .await
        .unwrap();
    assert_eq!(h1.id, h2.id, "second create must reuse the same container");
    assert_eq!(h1.name, h2.name);
    assert_eq!(h1.name, "tl-test-idem-1-main");

    // Only one container with the deterministic name.
    let listed = backend.containers_with_name(&h1.name).await.unwrap();
    assert_eq!(
        listed.len(),
        1,
        "expected exactly one container named {}",
        h1.name
    );

    // A different agent id gets a different container.
    let h3 = backend
        .create(opts("test-idem-1", Some("worker")))
        .await
        .unwrap();
    assert_ne!(h1.id, h3.id);
    assert_eq!(h3.name, "tl-test-idem-1-worker");

    backend.destroy(&h1).await.unwrap();
    backend.destroy(&h3).await.unwrap();
}
