//! `AgentRuntime`: one loop, two runtimes (spec §7). The runtime owns every
//! side effect — LLM calls, tool execution, approvals, checkpoints, time and
//! UUIDs — so `QueryLoop::drive` is replay-safe under Restate (Phase 3) and
//! directly testable in-memory today.
//!
//! Deviation note: spec §7 sketches `&mut self` methods; this trait uses
//! `&self` with interior mutability so read-only tool batches can run
//! concurrently through `run_local_tool` (spec §5.3 concurrent `ctx.run`
//! futures). Phase 3 verifies `Send` bounds against the pinned restate-sdk.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use the_loop_llm::{LlmProvider, ModelRequest};
use the_loop_sandbox::{SandboxBackend, SandboxHandle};
use the_loop_types::{AgentEvent, Message, ModelResponse, RiskLevel};
use uuid::Uuid;

use crate::artifacts::ArtifactStore;
use crate::error::HarnessError;
use crate::events::EventBuffer;
use crate::state::{LoopState, TodosCell};
use crate::tools::skills::SkillsIndex;
use crate::tools::spec::{Tool, ToolContext, ToolResult, ToolUse};

/// How the in-memory runtime resolves `Ask` decisions (Phase 9 adds real
/// approvals; spec §7 table).
#[derive(Debug, Clone)]
pub enum ApprovalResolver {
    /// `true` → every Ask is approved; `false` → every Ask is denied.
    AutoApprove(bool),
    /// Scripted decisions, consumed in order; exhausted → denied.
    Scripted(VecDeque<ApprovalDecision>),
}

/// One approval request (spec §10 event).
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub action: String,
    pub prompt: String,
    pub risk: RiskLevel,
}

/// Resolution of an approval request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    Deny(String),
}

/// Subagent wire types live in `the-loop-types` (phase-04 plan §types);
/// re-exported here so the runtime port reads naturally.
pub use the_loop_types::{
    ArtifactRef, Budget, PermissionPolicySnapshot, SubagentHandoff, SubagentReport, WorkspaceMode,
};

/// The runtime port (spec §7). Implementations: [`InMemoryRuntime`] (tests),
/// `RestateRuntime` (Phase 3). `async fn` in trait is intentional — the spec
/// §7 sketch carries `#[allow(async_fn_in_trait)]`; Send bounds are verified
/// against the pinned restate-sdk in Phase 3.
#[allow(async_fn_in_trait)]
pub trait AgentRuntime {
    /// One LLM call. `step` is the durable step name (Restate journal key).
    async fn llm(&self, step: &str, req: ModelRequest) -> Result<ModelResponse, HarnessError>;

    /// Execute one local tool call (timeout enforced here). Returns a tool
    /// result — logical failures are observations, never errors (spec §2).
    /// Takes the registry's `Arc<dyn Tool>` so durable runtimes can move it
    /// into a `'static` journaled closure (Phase 3).
    async fn run_local_tool(
        &self,
        step: &str,
        call: &ToolUse,
        tool: Arc<dyn Tool>,
        ctx: &ToolContext,
    ) -> ToolResult;

    /// Spawn a subagent (Phase 4). Never inside a journaled closure.
    async fn spawn_subagent(
        &self,
        handoff: SubagentHandoff,
    ) -> Result<SubagentReport, HarnessError>;

    /// Resolve an `Ask` permission decision (Phase 9 approvals).
    async fn await_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, HarnessError>;

    /// Remember a tool name for the rest of this invocation ("always allow").
    fn remember_allow(&self, _tool: &str) {}

    /// True when `remember_allow` already recorded this tool.
    fn session_allows(&self, _tool: &str) -> bool {
        false
    }

    /// Whether the approval that just completed asked to remember the tool.
    fn take_remember(&self) -> bool {
        false
    }

    /// Persist loop state (durable, bounded — spec §8).
    async fn checkpoint(&self, st: &LoopState) -> Result<(), HarnessError>;

    /// Append queued steering/user messages into state (spec §9).
    async fn drain_inbox(&self, st: &mut LoopState) -> Result<(), HarnessError>;

    /// Emit an event (bounded ring buffer, spec §10).
    fn emit(&self, ev: AgentEvent);

    /// Journaled clock — deterministic under replay (spec §8).
    fn now(&self) -> DateTime<Utc>;

    /// Journaled UUID — deterministic under replay (spec §8).
    fn uuid(&self) -> Uuid;

    /// Segment boundary check (spec §9); false in-memory.
    fn should_yield(&self, st: &LoopState) -> bool;

    /// Backend used for sandbox lifecycle.
    fn sandbox_backend(&self) -> &Arc<dyn SandboxBackend>;

    /// Attach the session sandbox created at session start.
    fn attach_sandbox(&self, handle: SandboxHandle);

    /// Everything a tool execution sees (phase-02 plan ToolContext).
    fn tool_context(
        &self,
        st: &LoopState,
        skills: &Arc<SkillsIndex>,
    ) -> Result<ToolContext, HarnessError>;
}

/// Direct-call runtime for tests and CLI-without-Restate (spec §7 table).
pub struct InMemoryRuntime {
    llm: Arc<dyn LlmProvider>,
    backend: Arc<dyn SandboxBackend>,
    handle: Mutex<Option<SandboxHandle>>,
    artifacts: Arc<dyn ArtifactStore>,
    approvals: Mutex<ApprovalResolver>,
    inbox: Mutex<VecDeque<Message>>,
    events: Mutex<EventBuffer>,
    now: DateTime<Utc>,
    uuid_counter: std::sync::atomic::AtomicU64,
}

impl InMemoryRuntime {
    pub fn new(
        llm: Arc<dyn LlmProvider>,
        backend: Arc<dyn SandboxBackend>,
        artifacts: Arc<dyn ArtifactStore>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            llm,
            backend,
            handle: Mutex::new(None),
            artifacts,
            approvals: Mutex::new(ApprovalResolver::AutoApprove(true)),
            inbox: Mutex::new(VecDeque::new()),
            events: Mutex::new(EventBuffer::new(500)),
            now,
            uuid_counter: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn with_approvals(mut self, resolver: ApprovalResolver) -> Self {
        self.approvals = Mutex::new(resolver);
        self
    }

    /// Queue a steering/user message to be drained at the next turn start.
    pub fn push_inbox(&self, msg: Message) {
        self.inbox
            .lock()
            .expect("inbox lock poisoned")
            .push_back(msg);
    }

    pub fn events(&self) -> Vec<AgentEvent> {
        self.events
            .lock()
            .expect("events lock poisoned")
            .events()
            .to_vec()
    }

    pub fn llm_provider(&self) -> &dyn LlmProvider {
        self.llm.as_ref()
    }
}

impl AgentRuntime for InMemoryRuntime {
    async fn llm(&self, step: &str, req: ModelRequest) -> Result<ModelResponse, HarnessError> {
        let resp = self.llm.complete(req, None).await?;
        crate::telemetry::observe_chat(step, self.llm.id(), &resp, 0.0);
        Ok(resp)
    }

    async fn run_local_tool(
        &self,
        _step: &str,
        call: &ToolUse,
        tool: Arc<dyn Tool>,
        ctx: &ToolContext,
    ) -> ToolResult {
        let started = self.now();
        let timeout = tool.spec().timeout;
        let result = tokio::time::timeout(timeout, tool.execute(ctx, call.input.clone())).await;
        let duration_ms = self
            .now()
            .signed_duration_since(started)
            .num_milliseconds()
            .max(0) as u64;
        let res = match result {
            Err(_elapsed) => {
                ToolResult::error(&call.id, format!("timed out after {}s", timeout.as_secs()))
            }
            Ok(Err(e)) => ToolResult::error(&call.id, e.to_string()),
            Ok(Ok(out)) => ToolResult::ok(&call.id, out.text),
        };
        let _ = duration_ms;
        crate::telemetry::observe_tool(&call.name, &call.id, res.is_error);
        res
    }

    async fn spawn_subagent(
        &self,
        handoff: SubagentHandoff,
    ) -> Result<SubagentReport, HarnessError> {
        // The in-memory runtime has no worker service (spawning is a durable
        // RPC — Restate only). Return a Failed report as the tool result so
        // in-memory loops stay deterministic; integration tests exercise the
        // real path.
        Ok(SubagentReport {
            subagent_id: handoff.subagent_id,
            agent_type: handoff.agent_type,
            status: the_loop_types::SubagentStatus::Failed,
            summary: String::new(),
            artifacts: Vec::new(),
            files_changed: Vec::new(),
            usage: the_loop_types::Usage::default(),
            error: Some(
                "subagent spawning requires the Restate runtime (no in-memory worker)".to_string(),
            ),
        })
    }

    async fn await_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, HarnessError> {
        crate::telemetry::global_metrics().approval_pending();
        let mut resolver = self.approvals.lock().expect("approvals lock poisoned");
        let decision = match &mut *resolver {
            ApprovalResolver::AutoApprove(true) => ApprovalDecision::Allow,
            ApprovalResolver::AutoApprove(false) => {
                ApprovalDecision::Deny("approval required (auto_approve is disabled)".to_string())
            }
            ApprovalResolver::Scripted(queue) => queue
                .pop_front()
                .unwrap_or_else(|| ApprovalDecision::Deny("approval script exhausted".into())),
        };
        drop(resolver);
        crate::telemetry::global_metrics().approval_settled();
        let _ = req.action;
        Ok(decision)
    }

    async fn checkpoint(&self, _st: &LoopState) -> Result<(), HarnessError> {
        Ok(())
    }

    async fn drain_inbox(&self, st: &mut LoopState) -> Result<(), HarnessError> {
        let mut inbox = self.inbox.lock().expect("inbox lock poisoned");
        while let Some(msg) = inbox.pop_front() {
            st.push(msg);
        }
        Ok(())
    }

    fn emit(&self, ev: AgentEvent) {
        self.events.lock().expect("events lock poisoned").push(ev);
    }

    fn now(&self) -> DateTime<Utc> {
        self.now
    }

    fn uuid(&self) -> Uuid {
        let counter = self
            .uuid_counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Deterministic: fixed namespace + counter, never v4 (spec §8).
        Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0000 | u128::from(counter))
    }

    fn should_yield(&self, _st: &LoopState) -> bool {
        false
    }

    fn sandbox_backend(&self) -> &Arc<dyn SandboxBackend> {
        &self.backend
    }

    fn attach_sandbox(&self, handle: SandboxHandle) {
        *self.handle.lock().expect("sandbox lock poisoned") = Some(handle);
    }

    fn tool_context(
        &self,
        st: &LoopState,
        skills: &Arc<SkillsIndex>,
    ) -> Result<ToolContext, HarnessError> {
        let handle = self
            .handle
            .lock()
            .expect("sandbox lock poisoned")
            .clone()
            .ok_or_else(|| {
                HarnessError::Tool(
                    "sandbox not attached — call QueryLoop::start_session first".to_string(),
                )
            })?;
        Ok(ToolContext {
            session_id: st.session_id.clone(),
            agent_id: st.agent_id.clone(),
            sandbox: handle,
            sandbox_backend: self.backend.clone(),
            artifacts: self.artifacts.clone(),
            file_reads: st.file_reads.clone(),
            todos: TodosCell::default(),
            skills: skills.clone(),
        })
    }
}
