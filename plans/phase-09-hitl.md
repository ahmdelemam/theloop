# Phase 9 — Human-in-the-Loop, Cancel & Approvals

**Depends on:** [Phase 3](phase-03-restate-session.md), [Phase 8](phase-08-production.md) (recommended)  
**Blocks:** none  
**Estimated effort:** 3–4 days

## Goals

Implement **human oversight** — harness standard #4. Agents pause for approval on destructive actions, resume durably after human response. Users can cancel long-running sessions.

## Acceptance criteria

- [ ] `PermissionPolicy` `Ask` decisions (Phase 2) route to `RestateRuntime::await_approval` — the primary approval path
- [ ] `request_approval` tool (`ToolKind::Durable`) lets the model ask proactively
- [ ] CLI `the-loop approve <session_id> --yes|--no` resolves awakeable
- [ ] CLI `the-loop cancel <session_id>` cancels in-flight invocation via admin API; run handler compensates
- [ ] Optional timeout on approval wait (default 24h)
- [ ] Pending approval persisted in `loop_state` **by the exclusive handler** before suspending, cleared after resume
- [ ] Shared `Session/approve` handler only validates and resolves the awakeable (no state writes)
- [ ] "Always allow this" decision adds a session-scoped allow rule

---

## Research summary

### Claude / Cursor permission model

- **Claude Code:** permission modes (default, acceptEdits, bypassPermissions); `request_approval` for destructive ops
- **Cursor:** per-action approval categories; user can auto-approve tool types
- **OpenAI Agents SDK:** guardrails + human-in-the-loop checkpoints

Harness principle: **deny by default** for shell, write, deploy; explicit human gate.

### Restate awakeables

From [Human-in-the-loop pattern](https://docs.restate.dev/ai/patterns/human-in-the-loop) and [External Events](https://docs.restate.dev/develop/ts/external-events):

1. `ctx.awakeable::<T>()` → `(id, promise)`
2. Send `id` to external approver (CLI, Slack, email)
3. `promise.await` → **handler suspends**, **no compute cost** on serverless
4. External system resolves via HTTP
5. Handler resumes from exact point

```rust
// Rust SDK (conceptual — verify exact API in restate-sdk docs)
let (id, promise) = ctx.awakeable::<ApprovalDecision>();
header.pending_approval = Some(PendingApproval { awakeable_id: id.clone(), .. });
ctx.set("loop_state", &Json(header.clone()));   // exclusive handler only

// Notify user (durable side effect)
ctx.run(|| notify_approval_requested(&session_id, &id)).await?;

let decision = promise.await?;
```

Resolve externally:
```bash
curl -X POST "http://localhost:8080/restate/awakeables/{id}/resolve" \
  -H 'content-type: application/json' \
  -d '"approved"'
```

Reference: [Workflows as Tools — awakeable example](https://docs.restate.dev/ai/patterns/tools)

### Why awakeables vs polling

| Approach | Problem |
|----------|---------|
| Poll DB for approval | Wastes compute; lost on crash unless custom persistence |
| Sleep loop | Burns worker; non-durable |
| **Awakeable** | Durable suspend; free while waiting; survives restart |

---

## `request_approval` tool

### Schema (presented to LLM)

```json
{
  "name": "request_approval",
  "description": "Request human approval before a destructive or high-risk action. Blocks until approved or rejected.",
  "parameters": {
    "type": "object",
    "properties": {
      "action": { "type": "string", "description": "What you want to do" },
      "risk_level": { "enum": ["low", "medium", "high"] },
      "details": { "type": "string" }
    },
    "required": ["action", "risk_level"]
  }
}
```

### Policy-triggered approvals (primary path)

Even if the model doesn't call `request_approval`, the **permission policy** forces it: `PermissionPolicy::decide` returns `Ask` for unmatched destructive tools in `Default` mode, for `ask` rules (e.g. `shell(git push*)`), and for `open_world` tools under the lethal-trifecta rule ([spec §13](agent-loop-spec.md)). The tool pipeline then calls `rt.await_approval(...)`:

```rust
// RestateRuntime
async fn await_approval(&mut self, req: ApprovalRequest) -> Result<ApprovalDecision, HarnessError> {
    let (id, promise) = self.ctx.awakeable::<Json<ApprovalDecision>>();
    self.st_header.pending_approval = Some(PendingApproval::new(&id, &req, self.now()));
    self.st_header.status = TaskStatus::AwaitingApproval;
    self.flush_header();                                         // exclusive handler: ctx.set allowed
    self.ctx.run(|| notify_approval_requested(&req, &id)).name("approval.notify").await?;

    let timeout = self.ctx.sleep(self.app.hitl.timeout);
    let decision = restate_sdk::select! {
        d = promise => d?.0,
        _ = timeout => ApprovalDecision::Rejected { by: "system".into(), reason: "approval timeout".into() },
    };

    self.st_header.pending_approval = None;                      // cleared here, not in `approve`
    self.st_header.status = TaskStatus::Running;
    self.flush_header();
    Ok(decision)
}
```

Rejected → the tool result is `is_error: "rejected by <by>: <reason>"`; the model continues with that information. Verify `select!` syntax against the pinned SDK.

Maps to Claude Code permission prompts and Cursor approval categories.

---

## Types

```rust
#[derive(Serialize, Deserialize, Clone)]
pub struct PendingApproval {
    pub awakeable_id: String,
    pub action: String,
    pub risk_level: RiskLevel,
    pub details: String,
    pub requested_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum ApprovalDecision {
    Approved { by: String, note: Option<String>, remember: Option<ApprovalScope> },
    Rejected { by: String, reason: String },
}

#[derive(Serialize, Deserialize, Clone)]
pub enum ApprovalScope {
    ThisCall,
    Session(Rule),   // e.g. shell(cargo test*) added to the session allow rules
}
```

---

## `Session` shared `approve` handler

```rust
#[shared]
async fn approve(
    &self,
    ctx: SharedObjectContext<'_>,
    req: ApproveRequest,
) -> Result<(), HandlerError> {
    let header: LoopStateHeader = ctx.get::<Json<_>>("loop_state").await?.map(|j| j.0).unwrap_or_default();
    let pending = header.pending_approval.ok_or(TerminalError::new("no pending approval"))?;

    if req.awakeable_id != pending.awakeable_id {
        return Err(TerminalError::new("awakeable id mismatch").into());
    }

    ctx.resolve_awakeable(&req.awakeable_id, Json(req.decision));
    Ok(())   // no ctx.set here: shared handlers are read-only; run handler clears pending_approval
}
```

**Why no state write:** `SharedObjectContext` cannot mutate state. The exclusive handler wakes up from the awakeable and clears `pending_approval` itself. Verify exact `resolve_awakeable` signature in the pinned `restate-sdk` version.

**Parallel tool calls:** if two calls in one batch need approval, request them **sequentially** (one pending approval per session) — simpler UX and matches the single `pending_approval` slot.

---

## Approval timeout

Combine awakeable with durable timer ([HITL with timeout](https://docs.restate.dev/ai/patterns/human-in-the-loop)):

```rust
use restate_sdk::select;

let approval = ctx.awakeable::<ApprovalDecision>();
let timeout = ctx.sleep(Duration::from_secs(config.approval_timeout_secs));

// Rust SDK select! macro — first completes wins
let decision = restate_sdk::select! {
    d = approval.promise => d?,
    _ = timeout => ApprovalDecision::Rejected {
        by: "system".into(),
        reason: "approval timeout".into(),
    },
};
```

**Why timeout:** Prevent sessions hanging forever (EU AI Act oversight — stoppable agents).

---

## Cancel flow

### CLI

```bash
the-loop cancel <session_id>
```

### Implementation

Use Restate Admin API:

```bash
# List invocations for session
restate invocations list --service Session --object-key <session_id>

# Cancel graceful
restate invocations cancel <invocation_id>
```

Or HTTP:
```
POST /invocations/{id}/cancel
```

Reference: [Cancel invocation](https://docs.restate.dev/admin-api/invocation/cancel-an-invocation)

### State update (compensation in the run handler)

There is no `cancel` handler: a shared handler cannot write state and an exclusive one would queue behind the running `submit`. The CLI looks up the active invocation (`restate invocations list` / admin API filtered by `Session` + key) and cancels it. Restate delivers the cancellation as a terminal error at the running handler's next await (including a suspended awakeable wait) and propagates it to child `Worker` invocations. `drive_and_settle` catches it and runs compensation ([spec §9.5](agent-loop-spec.md)): pair dangling tool uses with error results → `status = Cancelled` → destroy sandbox (`ctx.run`) → emit `Finished`.

If the session is idle (no in-flight invocation), `cancel` is a no-op that prints the current status.

---

## Status API extension

```json
{
  "session_id": "...",
  "status": "running",
  "turn": 12,
  "pending_approval": {
    "action": "Run shell: cargo test",
    "risk_level": "medium",
    "requested_at": "2026-06-19T10:00:00Z"
  }
}
```

CLI `status` prints approval prompt when pending.

---

## CLI `approve` command

```bash
the-loop approve <session_id> --yes --note "looks good"
the-loop approve <session_id> --no --reason "run tests first"
```

Calls `Session/{session_id}/approve` via ingress.

---

## Notification hooks (v1 minimal)

```rust
async fn notify_approval_requested(session_id: &str, approval: &PendingApproval) -> Result<()> {
    tracing::warn!(
        session_id,
        action = %approval.action,
        "APPROVAL REQUIRED — run: the-loop approve {session_id} --yes"
    );
    // v2: Slack webhook, email
    Ok(())
}
```

Durable via `ctx.run` — notification sent once on replay skip.

---

## Security

- Approve requires knowing `session_id` (UUID) — not guessable
- v2: add API token for approve endpoint
- Log all approval decisions with `by` identity (OS user in CLI)

---

## Tests

| Test | Description |
|------|-------------|
| `approval_blocks_until_resolve` | Integration with Restate |
| `approval_timeout_rejects` | Sleep wins |
| `ask_rule_triggers_approval` | `shell(git push*)` → awakeable created |
| `rejection_is_observation` | Rejected → `is_error` tool result, loop continues |
| `remember_scope_adds_rule` | "Always allow" → next matching call auto-allowed |
| `approve_handler_readonly` | `approve` performs no state writes; `submit` clears pending |
| `cancel_while_awaiting_approval` | Cancel during suspension → Cancelled, sandbox destroyed |

---

## EU AI Act note

High-risk AI obligations (Aug 2026) require **human oversight** artifacts. Approval journal in Restate + structured logs provides audit trail:
- Who approved
- What action
- When
- Model context snapshot ID (artifact ref)

Document in `docs/DECISIONS.md` ADR-009.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Orphaned awakeable if approve never comes | Timeout + manual resolve via admin UI |
| User approves wrong session | Display full action details in CLI prompt |
| Shared handler resolve race | Single pending approval per session |

## Completion

After Phase 9, the core harness loop is **feature-complete**. Remaining v1 tracks: deployment ([Phase 10](phase-10-gitops-k3d.md)), memory ([Phase 11](phase-11-agent-memory.md)), evals ([Phase 12](phase-12-evals.md)). v2 items: HTTP API, A2A, Restate Cloud production.

→ [00-master-plan.md](00-master-plan.md)
