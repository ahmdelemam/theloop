//! Shared test fixtures: a recording mock LLM, a sleepy probe tool, and a
//! local-fs harness assembly helper.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use the_loop_harness::{
    AgentProfile, ArtifactStore, ContextPipeline, FsArtifactStore, HookRegistry, InMemoryRuntime,
    Limits, LoopState, PermissionMode, PermissionPolicy, QueryLoop, SandboxLaunchConfig, Tool,
    ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolRegistry, ToolSpec, ToolUse,
};
use the_loop_llm::{LlmError, LlmProvider, ModelCaps, ModelRequest, PricePerMtok};
use the_loop_sandbox::{LocalFsSandboxBackend, SandboxBackend};
use the_loop_types::{ContentBlock, Message, ModelResponse, Role, StopReason, Usage};

pub const NOW: fn() -> DateTime<Utc> =
    || DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();

/// A mock LLM that records every `ModelRequest` the loop sends — used to
/// assert prefix stability, tool-result presence, reasoning round-trips.
pub struct RecordingMockLlm {
    pub id: String,
    script: Mutex<VecDeque<ModelResponse>>,
    fallback: ModelResponse,
    pub requests: Mutex<Vec<ModelRequest>>,
}

impl std::fmt::Debug for RecordingMockLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingMockLlm")
            .field("id", &self.id)
            .finish()
    }
}

pub fn text_response(text: &str) -> ModelResponse {
    ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
        },
        stop_reason: StopReason::EndTurn,
        usage: Usage {
            output_tokens: 1,
            ..Default::default()
        },
        model: "mock".into(),
    }
}

pub fn tool_response(id: &str, name: &str, input: serde_json::Value) -> ModelResponse {
    ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, name, input)],
        },
        stop_reason: StopReason::ToolUse,
        usage: Usage {
            output_tokens: 1,
            ..Default::default()
        },
        model: "mock".into(),
    }
}

impl RecordingMockLlm {
    pub fn new(id: &str, script: Vec<ModelResponse>) -> Self {
        Self {
            id: id.into(),
            script: Mutex::new(script.into()),
            fallback: text_response("fallback"),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl LlmProvider for RecordingMockLlm {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(
        &self,
        req: ModelRequest,
        _on_delta: Option<&the_loop_llm::DeltaSink>,
    ) -> Result<ModelResponse, LlmError> {
        self.requests.lock().unwrap().push(req);
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone()))
    }
}

/// A test tool that sleeps — for parallel/sequential timing assertions.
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
            timeout: std::time::Duration::from_secs(5),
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
        tokio::time::sleep(std::time::Duration::from_millis(self.sleep_ms)).await;
        Ok(ToolOutput::new(format!(
            "{} saw {}",
            self.spec.name,
            args["x"].as_str().unwrap_or("?")
        )))
    }
}

/// A probe tool returning a big string (for spill tests).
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
            timeout: std::time::Duration::from_secs(5),
            // tiny cap → forces a spill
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

pub fn test_agent(id: &str, provider: &str, context_window: u64, max_output: u32) -> AgentProfile {
    AgentProfile {
        name: "main".into(),
        model_alias: "main".into(),
        model_id: id.into(),
        model_provider: provider.into(),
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

pub struct Harness {
    pub tmp: tempfile::TempDir,
    pub loop_: QueryLoop,
    pub runtime: InMemoryRuntime,
    pub artifacts: Arc<dyn ArtifactStore>,
    pub backend: Arc<dyn SandboxBackend>,
}

pub fn build_harness(
    llm: Arc<dyn LlmProvider>,
    limits: Limits,
    context_window: u64,
    max_output: u32,
) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let artifacts: Arc<dyn ArtifactStore> =
        Arc::new(FsArtifactStore::new(tmp.path().join("artifacts")));
    let backend: Arc<dyn SandboxBackend> =
        Arc::new(LocalFsSandboxBackend::new(tmp.path().join("artifacts")));
    let registry = ToolRegistry::builtin(Arc::new(
        the_loop_harness::SkillsIndex::load(tmp.path().join("skills")).unwrap(),
    ));
    let permissions = Arc::new(PermissionPolicy::new(PermissionMode::Default));
    let agent = test_agent("mock-model", "mock-a", context_window, max_output);
    let context = ContextPipeline::new(
        &agent.caps,
        context_window,
        max_output,
        limits.clone(),
        artifacts.clone(),
    );
    let loop_ = QueryLoop::new(
        Arc::new(registry),
        permissions,
        Arc::new(HookRegistry::new()),
        context,
        agent,
        limits,
        SandboxLaunchConfig {
            image: String::new(),
            network: the_loop_sandbox::SandboxNetwork::Isolated,
            workspace_mount: tmp.path().join("artifacts").join("ws"),
            memory_limit_mb: None,
            cpu_quota: None,
        },
    );
    let runtime = InMemoryRuntime::new(llm, backend.clone(), artifacts.clone(), NOW());
    Harness {
        tmp,
        loop_,
        runtime,
        artifacts,
        backend,
    }
}

pub fn session(_harness: &Harness, id: &str) -> LoopState {
    LoopState::new(id, "main", NOW())
}

pub async fn start(h: &Harness, st: &mut LoopState) {
    h.loop_.start_session(&h.runtime, st).await.unwrap();
    st.push(Message::user("goal: do the thing"));
}

/// Convenience: run a scripted conversation to completion.
pub async fn drive(h: &Harness, st: &mut LoopState) -> the_loop_harness::RunOutcome {
    h.loop_.drive(&h.runtime, st).await.unwrap()
}

/// Extract tool result blocks from a Tool-role message.
pub fn result_ids(msg: &Message) -> Vec<String> {
    msg.content
        .iter()
        .map(|b| match b {
            ContentBlock::ToolResult { tool_use_id, .. } => tool_use_id.clone(),
            _ => String::new(),
        })
        .collect()
}

pub fn result_text(msg: &Message) -> Vec<(String, String, bool)> {
    msg.content
        .iter()
        .map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => (
                tool_use_id.clone(),
                content
                    .iter()
                    .filter_map(|p| match p {
                        the_loop_types::ToolResultPart::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                *is_error,
            ),
            _ => (String::new(), String::new(), false),
        })
        .collect()
}

/// A tool use that must be denied by the policy.
pub fn shell_use(id: &str, command: &str) -> ToolUse {
    ToolUse {
        id: id.into(),
        name: "shell".into(),
        input: serde_json::json!({"command": command}),
    }
}

pub fn _unused_path(_p: PathBuf) {}
