//! Shared integration-test fixtures (phase-03 plan test table).
//!
//! The tests run against the REAL running Restate server (compose, port 8080)
//! with an in-process worker (a real tokio server) and a mock LLM HTTP
//! endpoint — no testcontainers dependency on this machine. Worker
//! registration is serialized across tests (one `Session` service per
//! Restate deployment); every test uses a unique session id.
//!
//! "Crash" simulation: hooks panic inside the handler task (once), which
//! kills the in-flight invocation mid-turn — Restate retries the invocation
//! and the journal replays (the worker process stays up; the replay path is
//! identical to a process restart).

#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use restate_sdk::prelude::{Endpoint, HttpServer};
use the_loop_harness::{
    AgentProfile, ArtifactStore, ContextPipeline, FsArtifactStore, Hook, HookRegistry, Limits,
    LoopState, PermissionPolicy, QueryLoop, SandboxLaunchConfig, StopDecision, Tool,
    ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolRegistry, ToolSpec,
};
use the_loop_llm::{LlmProvider, ModelCaps, PricePerMtok};
pub use the_loop_restate::{AppState, Session};
use the_loop_sandbox::{
    ExecResult, ExecSpec, SandboxBackend, SandboxCreateOptions, SandboxError, SandboxHandle,
    SandboxNetwork,
};
use the_loop_types::{SendResponse, StatusResponse};

/// Restate ingress used by the tests (compose server).
pub const INGRESS: &str = "http://localhost:8080";
/// Restate admin API (deployments, health) — compose maps it to :9070.
pub const ADMIN: &str = "http://localhost:9070";

/// Serializes worker registration across tests (single `Session` service).
pub static REGISTER_LOCK: Mutex<()> = Mutex::new(());

/// Fail fast (with a clear message) when the Restate server is unreachable.
pub async fn ensure_restate() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("build client");
    match client.get(format!("{ADMIN}/health")).send().await {
        Ok(r) if r.status().is_success() => {}
        Ok(r) => panic!(
            "Restate server not healthy at {ADMIN} (got {}); \
             start it with `docker compose up -d` in the repo root",
            r.status()
        ),
        Err(e) => panic!(
            "Restate server unreachable at {ADMIN}: {e}; \
             start it with `docker compose up -d` in the repo root"
        ),
    }
}

pub fn unique_id(tag: &str) -> String {
    format!("{tag}-{}", uuid::Uuid::new_v4())
}

// ---------------------------------------------------------------------------
// Mock LLM HTTP endpoint (OpenAI chat-completions shape)
// ---------------------------------------------------------------------------

/// A scripted OpenAI-shaped LLM endpoint. Records every request body.
pub struct MockLlm {
    pub addr: SocketAddr,
    pub requests: Arc<Mutex<Vec<serde_json::Value>>>,
    script: Arc<Mutex<VecDeque<serde_json::Value>>>,
    /// Extra per-response delay (keeps invocations in-flight on demand).
    delay: Duration,
    task: tokio::task::JoinHandle<()>,
}

pub fn text_response(text: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 2 }
    })
}

pub fn tool_response(id: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
    tool_batch_response(vec![(id, name, args)])
}

/// One assistant message carrying MANY tool calls (a real model batch).
pub fn tool_batch_response(calls: Vec<(&str, &str, serde_json::Value)>) -> serde_json::Value {
    let tool_calls: Vec<serde_json::Value> = calls
        .iter()
        .map(|(id, name, args)| {
            serde_json::json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": serde_json::to_string(args).unwrap()
                }
            })
        })
        .collect();
    serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": tool_calls
            },
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 2 }
    })
}

pub fn truncated_text(text: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": { "role": "assistant", "content": text },
            "finish_reason": "length"
        }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 2 }
    })
}

pub fn truncated_tool(id: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
    let mut v = tool_response(id, name, args);
    v["choices"][0]["finish_reason"] = serde_json::json!("length");
    v
}

impl MockLlm {
    pub async fn start(script: Vec<serde_json::Value>) -> Arc<Self> {
        Self::start_with_delay(script, Duration::from_millis(25)).await
    }

    pub async fn start_with_delay(script: Vec<serde_json::Value>, delay: Duration) -> Arc<Self> {
        let script = Arc::new(Mutex::new(script.into_iter().collect::<VecDeque<_>>()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let s = script.clone();
        let r = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let s = s.clone();
                let r = r.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let s = s.clone();
                        let r = r.clone();
                        async move {
                            let body = http_body_util::BodyExt::collect(req.into_body())
                                .await
                                .unwrap_or_default()
                                .to_bytes();
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                            r.lock().unwrap().push(parsed);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            let resp = s
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_else(|| text_response("fallback"));
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from(resp.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
        Arc::new(Self {
            addr,
            requests,
            script,
            delay,
            task,
        })
    }

    pub fn requests(&self) -> Vec<serde_json::Value> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------------------
// In-process worker (real tokio server serving the Session object)
// ---------------------------------------------------------------------------

pub struct Worker {
    pub app: Arc<AppState>,
    pub _guard: MutexGuard<'static, ()>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Worker {
    /// Bind an ephemeral port, serve the Session object, register the
    /// deployment with the running Restate server.
    pub async fn start(app: Arc<AppState>) -> Self {
        ensure_restate().await;
        // Poison-tolerant: a crashed sibling test must not wedge the rest.
        let guard = REGISTER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = Endpoint::builder().bind(Session(app.clone())).build();
        let task = tokio::spawn(async move {
            HttpServer::new(endpoint).serve(listener).await;
        });
        register_deployment(port).await;
        Self {
            app,
            _guard: guard,
            task: Some(task),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

/// Register the worker with the running Restate server (container reaches the
/// host worker via `host.docker.internal`, set by docker-compose extra_hosts).
pub async fn register_deployment(port: u16) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{ADMIN}/deployments"))
        .json(&serde_json::json!({
            "uri": format!("http://host.docker.internal:{port}"),
            "force": true
        }))
        .send()
        .await
        .expect("POST /deployments");
    if !resp.status().is_success() {
        panic!(
            "deployment registration failed: {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
}

// ---------------------------------------------------------------------------
// Ingress client helpers
// ---------------------------------------------------------------------------

pub async fn submit(session_id: &str, text: &str, idempotency_key: &str) -> SendResponse {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{INGRESS}/Session/{session_id}/submit/send"))
        .header("idempotency-key", idempotency_key)
        .json(&serde_json::json!({ "text": text }))
        .send()
        .await
        .expect("POST submit/send");
    if !resp.status().is_success() {
        panic!(
            "submit failed: {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    resp.json().await.expect("send response json")
}

pub async fn status(session_id: &str) -> StatusResponse {
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{INGRESS}/Session/{session_id}/status"))
        .send()
        .await
        .expect("GET status");
    if !resp.status().is_success() {
        panic!(
            "status failed: {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    resp.json().await.expect("status json")
}

pub async fn events(session_id: &str, since: u64) -> Vec<the_loop_types::AgentEvent> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{INGRESS}/Session/{session_id}/events"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&since).unwrap())
        .send()
        .await
        .expect("POST events");
    if !resp.status().is_success() {
        panic!(
            "events failed: {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    resp.json().await.expect("events json")
}

/// Poll until terminal status (or timeout).
pub async fn poll_done(
    session_id: &str,
    timeout: Duration,
) -> Result<StatusResponse, StatusResponse> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let s = status(session_id).await;
        if s.is_terminal() {
            return Ok(s);
        }
        if tokio::time::Instant::now() > deadline {
            return Err(s);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Poll until a predicate holds (e.g. progress beyond a previous run), then
/// return the first matching status. Needed for follow-ups: the status stays
/// `Done` from the previous run until the new run checkpoints.
pub async fn poll_until<F: Fn(&StatusResponse) -> bool>(
    session_id: &str,
    pred: F,
    timeout: Duration,
) -> StatusResponse {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let s = status(session_id).await;
        if pred(&s) {
            return s;
        }
        assert!(
            tokio::time::Instant::now() <= deadline,
            "condition not reached before timeout; last status: {s:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// Harness assembly (mirrors the Phase 2 in-memory fixtures)
// ---------------------------------------------------------------------------

pub fn test_agent(context_window: u64, max_output: u32) -> AgentProfile {
    AgentProfile {
        name: "main".into(),
        model_alias: "main".into(),
        model_id: "mock-model".into(),
        model_provider: "openai_compatible".into(),
        caps: ModelCaps {
            tools: true,
            parallel_tool_calls: true,
            json_schema: true,
            reasoning: true,
            prompt_cache: true,
        },
        context_window,
        max_output_tokens: max_output,
        price: PricePerMtok {
            input: 3.0,
            cached_input: 0.3,
            output: 15.0,
        },
        system_prompt: "TEST SYSTEM PROMPT".into(),
        tools: None,
    }
}

/// Default limits used by most tests (no segmenting, high caps).
pub fn default_limits() -> Limits {
    Limits {
        max_turns: 50,
        turns_per_invocation: 1000,
        ..Default::default()
    }
}

/// Build the worker app + mock LLM for a scripted run.
pub async fn build_app(
    script: Vec<serde_json::Value>,
    limits: Limits,
    tools: Vec<Arc<dyn Tool>>,
    hooks: Vec<Arc<dyn Hook>>,
    permissions: Arc<PermissionPolicy>,
    context_window: u64,
    max_output: u32,
) -> (
    Arc<AppState>,
    Arc<MockLlm>,
    Arc<CountingBackend>,
    tempfile::TempDir,
) {
    let llm = MockLlm::start(script).await;
    let provider: Arc<dyn LlmProvider> =
        Arc::new(the_loop_llm::adapters::OpenAiCompatibleProvider::new_test(
            reqwest::Client::new(),
            format!("http://{}", llm.addr),
            "",
        ));
    let tmp = tempfile::tempdir().unwrap();
    let backend = Arc::new(CountingBackend::new(Arc::new(
        the_loop_sandbox::LocalFsSandboxBackend::new(tmp.path().join("artifacts")),
    )));
    let artifacts: Arc<dyn ArtifactStore> =
        Arc::new(FsArtifactStore::new(tmp.path().join("artifacts")));
    let skills = the_loop_harness::SkillsIndex::load(tmp.path().join("skills")).unwrap();
    let mut registry = ToolRegistry::builtin(Arc::new(skills));
    for tool in &tools {
        registry.register(tool.clone());
    }
    let agent = test_agent(context_window, max_output);
    let context = ContextPipeline::new(
        &agent.caps,
        context_window,
        max_output,
        limits.clone(),
        artifacts.clone(),
    );
    let mut hook_registry = HookRegistry::new();
    for h in &hooks {
        hook_registry.push(h.clone());
    }
    let loop_ = QueryLoop::new(
        Arc::new(registry),
        permissions,
        Arc::new(hook_registry),
        context,
        agent,
        limits.clone(),
        SandboxLaunchConfig {
            image: String::new(),
            network: SandboxNetwork::Isolated,
            workspace_mount: tmp.path().join("artifacts").join("ws"),
            memory_limit_mb: None,
            cpu_quota: None,
        },
    );
    let app = AppState::for_tests(loop_, provider, backend.clone(), limits, artifacts);
    (app, llm, backend, tmp)
}

// ---------------------------------------------------------------------------
// Tools, hooks, backends used across the tests
// ---------------------------------------------------------------------------

/// Probe tool that sleeps — parallel/sequential timing assertions.
pub struct ProbeTool {
    spec: ToolSpec,
    sleep_ms: u64,
}

impl ProbeTool {
    pub fn new(name: &str, read_only: bool, sleep_ms: u64) -> Self {
        let spec = ToolSpec {
            name: name.to_string(),
            description: "probe".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"]
            }),
            annotations: if read_only {
                ToolAnnotations::read_only()
            } else {
                ToolAnnotations::destructive()
            },
            kind: ToolKind::Local,
            timeout: Duration::from_secs(5),
            max_output_tokens: 1_000,
        };
        Self { spec, sleep_ms }
    }
}

#[async_trait::async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        Ok(ToolOutput::new(format!(
            "{} saw {}",
            self.spec.name,
            args["x"].as_str().unwrap_or("?")
        )))
    }
}

/// Slow tool — the runtime's per-call timeout must cut it off.
pub struct SlowTool {
    spec: ToolSpec,
}

impl SlowTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "slow_tool".into(),
            description: "slow".into(),
            input_schema: serde_json::json!({"type": "object"}),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_millis(100),
            max_output_tokens: 100,
        };
        Self { spec }
    }
}

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(ToolOutput::new("too late"))
    }
}

/// Returns a large string — spill-to-artifact assertions.
pub struct BigOutputTool {
    spec: ToolSpec,
    len: usize,
}

impl BigOutputTool {
    pub fn new(len: usize) -> Self {
        let spec = ToolSpec {
            name: "big_output".into(),
            description: "returns a big string".into(),
            input_schema: serde_json::json!({"type": "object"}),
            annotations: ToolAnnotations::read_only(),
            kind: ToolKind::Local,
            timeout: Duration::from_secs(5),
            max_output_tokens: 100,
        };
        Self { spec, len }
    }
}

#[async_trait::async_trait]
impl Tool for BigOutputTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::new("x".repeat(self.len)))
    }
}

/// Stop hook that forces continuation (capped by max_stop_hook_retries).
pub struct NeverStop;

#[async_trait::async_trait]
impl Hook for NeverStop {
    async fn stop(&self, _st: &LoopState) -> Result<StopDecision, the_loop_harness::HarnessError> {
        Ok(StopDecision::Continue("tests are failing; fix them".into()))
    }
}

/// Crash-simulation hook: panics exactly once at the chosen phase, killing
/// the in-flight invocation mid-turn (Restate replays from the journal).
pub struct KillHook {
    pub fire: Arc<AtomicBool>,
    pub at_session_start: bool,
}

impl KillHook {
    pub fn new(at_session_start: bool) -> Self {
        Self {
            fire: Arc::new(AtomicBool::new(false)),
            at_session_start,
        }
    }

    fn maybe_kill(&self) {
        if !self.fire.swap(true, Ordering::SeqCst) {
            panic!("simulated worker crash (kill hook)");
        }
    }
}

#[async_trait::async_trait]
impl Hook for KillHook {
    async fn session_start(&self, _st: &LoopState) -> Result<(), the_loop_harness::HarnessError> {
        if self.at_session_start {
            self.maybe_kill();
        }
        Ok(())
    }

    async fn stop(&self, _st: &LoopState) -> Result<StopDecision, the_loop_harness::HarnessError> {
        if !self.at_session_start {
            self.maybe_kill();
        }
        Ok(StopDecision::Allow)
    }
}

/// Wrapping backend that counts create/destroy executions (replay-duplication
/// assertions). Local-fs backed; deterministic names come from the inner
/// backend (spec §8 get-or-create).
pub struct CountingBackend {
    inner: Arc<dyn SandboxBackend>,
    pub creates: AtomicU64,
    pub destroys: AtomicU64,
}

impl CountingBackend {
    pub fn new(inner: Arc<dyn SandboxBackend>) -> Self {
        Self {
            inner,
            creates: AtomicU64::new(0),
            destroys: AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for CountingBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CountingBackend").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl SandboxBackend for CountingBackend {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn create(&self, opts: SandboxCreateOptions) -> Result<SandboxHandle, SandboxError> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        self.inner.create(opts).await
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        spec: ExecSpec,
    ) -> Result<ExecResult, SandboxError> {
        self.inner.exec(handle, spec).await
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError> {
        self.inner.read_file(handle, path).await
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        content: &[u8],
    ) -> Result<(), SandboxError> {
        self.inner.write_file(handle, path, content).await
    }

    async fn destroy(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.destroys.fetch_add(1, Ordering::SeqCst);
        self.inner.destroy(handle).await
    }
}

// ---------------------------------------------------------------------------
// Wire-body inspection helpers
// ---------------------------------------------------------------------------

/// The `messages` array of a recorded request body.
pub fn messages_of(req: &serde_json::Value) -> Vec<serde_json::Value> {
    req["messages"].as_array().cloned().unwrap_or_default()
}

/// The system prompt of a recorded request body (first system message).
pub fn system_of(req: &serde_json::Value) -> String {
    req["messages"]
        .as_array()
        .and_then(|msgs| {
            msgs.iter()
                .find(|m| m["role"] == "system")
                .and_then(|m| m["content"].as_str().map(String::from))
        })
        .unwrap_or_default()
}

/// Concatenated text of every message part (search convenience): strings,
/// part arrays, tool-call arguments, and bare tool-result arrays.
pub fn all_content(req: &serde_json::Value) -> String {
    let mut out = String::new();
    for m in messages_of(req) {
        match &m["content"] {
            serde_json::Value::String(s) => out.push_str(s),
            serde_json::Value::Array(parts) => {
                for p in parts {
                    if let Some(s) = p["text"].as_str() {
                        out.push_str(s);
                    }
                }
            }
            _ => {}
        }
        if let Some(calls) = m["tool_calls"].as_array() {
            for c in calls {
                if let Some(args) = c["function"]["arguments"].as_str() {
                    out.push_str(args);
                }
            }
        }
        // `role: tool` wire messages are bare arrays of result entries.
        if let Some(entries) = m.as_array() {
            for e in entries {
                if let Some(s) = e["content"].as_str() {
                    out.push_str(s);
                }
            }
        }
    }
    out
}
