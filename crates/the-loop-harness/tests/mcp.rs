//! Phase 7: a local stdio MCP server, naming, and call timeout.

use std::sync::Arc;

use the_loop_harness::ToolError;
use the_loop_harness::mcp::{McpConfig, McpManager};
use the_loop_sandbox::{LocalFsSandboxBackend, SandboxBackend, SandboxHandle};
use the_loop_types::SandboxHandleWire;

fn ctx(dir: &std::path::Path) -> the_loop_harness::ToolContext {
    let backend: Arc<dyn SandboxBackend> = Arc::new(LocalFsSandboxBackend::new(dir.to_path_buf()));
    let handle: SandboxHandle = SandboxHandleWire {
        backend: "local_fs".into(),
        id: "s".into(),
        name: "s".into(),
        session_id: "s".into(),
        agent_id: Some("main".into()),
        workspace: dir.display().to_string(),
    }
    .into();
    the_loop_harness::ToolContext {
        session_id: "s".into(),
        agent_id: "main".into(),
        sandbox: handle,
        sandbox_backend: backend,
        artifacts: Arc::new(the_loop_harness::FsArtifactStore::new(
            dir.join("artifacts"),
        )),
        file_reads: Default::default(),
        todos: Default::default(),
        skills: Arc::new(the_loop_harness::SkillsIndex::default()),
    }
}

fn config(timeout_secs: u64) -> McpConfig {
    let raw = format!(
        r#"
defer_threshold: 20
servers:
  mock:
    transport: stdio
    command: "{exe}"
    timeout_secs: {timeout_secs}
"#,
        exe = env!("CARGO_BIN_EXE_mcp_mock"),
    );
    serde_yaml::from_str(&raw).unwrap()
}

#[tokio::test]
async fn mcp_mock_stdio() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = McpManager::connect_all(&config(10)).await.unwrap();
    let echo = mgr
        .registration()
        .tools
        .iter()
        .find(|t| t.spec().name == "mcp__mock__echo")
        .expect("echo registered");
    assert!(!echo.spec().annotations.read_only);
    assert!(echo.spec().annotations.destructive);
    assert!(!echo.spec().annotations.idempotent);
    assert!(echo.spec().annotations.open_world);
    let out = echo
        .execute(&ctx(dir.path()), serde_json::json!({"text": "hello"}))
        .await
        .unwrap();
    assert_eq!(out.text, "hello");
    mgr.shutdown().await;
}

#[tokio::test]
async fn mcp_call_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = McpManager::connect_all(&config(1)).await.unwrap();
    let hang = mgr
        .registration()
        .tools
        .iter()
        .find(|t| t.spec().name == "mcp__mock__hang")
        .expect("hang registered");
    let err = hang
        .execute(&ctx(dir.path()), serde_json::json!({}))
        .await
        .unwrap_err();
    match err {
        ToolError::Recoverable(msg) => assert!(msg.contains("timed out"), "{msg}"),
        other => panic!("expected a recoverable timeout, got {other}"),
    }
    mgr.shutdown().await;
}
