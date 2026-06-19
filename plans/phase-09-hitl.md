# Phase 9 — Human-in-the-Loop, Cancel & Approvals

**Depends on:** [Phase 3](phase-03-restate-session.md), [Phase 8](phase-08-production.md) (recommended)  
**Blocks:** none  
**Estimated effort:** 3–4 days

## Goals

Implement **human oversight** — harness standard #4. Agents pause for approval on destructive actions, resume durably after human response. Users can cancel long-running sessions.

## Acceptance criteria

- [ ] `request_approval` tool creates Restate awakeable and suspends handler
- [ ] CLI `the-loop approve <session_id> --yes|--no` resolves awakeable
- [ ] CLI `the-loop cancel <session_id>` cancels in-flight invocation
- [ ] Optional timeout on approval wait (default 24h)
- [ ] Approval requests persisted in `TaskState` for status polling
- [ ] Shared `Session/approve` handler resolves awakeable by ID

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
ctx.set("pending_approval", &PendingApproval { id: id.clone(), .. }).await?;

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

### Auto-trigger rules (hooks)

Even if model doesn't call tool, **hooks** can force approval:

```rust
impl HarnessHooks for ProductionHooks {
    fn pre_tool_use(&self, call: &ToolCall) -> Result<(), HookBlocked> {
        if matches!(call.name.as_str(), "shell" | "write_file") && self.config.require_approval {
            return Err(HookBlocked::RequiresApproval(/* ... */));
        }
        Ok(())
    }
}
```

Maps to Claude deny-first + prompt for approval.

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
    Approved { by: String, note: Option<String> },
    Rejected { by: String, reason: String },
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
    let pending: PendingApproval = ctx.get("pending_approval").await?
        .ok_or(TerminalError::new("no pending approval"))?;

    if req.awakeable_id != pending.awakeable_id {
        return Err(TerminalError::new("awakeable id mismatch").into());
    }

    ctx.resolve_awakeable(&req.awakeable_id, &req.decision)?;

    let mut state: TaskState = ctx.get("task_state").await?.unwrap_or_default();
    state.pending_approval = None;
    ctx.set("task_state", &state).await?;

    Ok(())
}
```

Verify exact `resolve_awakeable` API on `SharedObjectContext` in pinned `restate-sdk` version.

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

### State update

Shared `cancel` handler sets `TaskStatus::Cancelled` in K/V (best-effort if run handler still active). Cancel causes run handler to receive cancellation error on next await.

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
| `cancel_sets_status` | Cancelled state |
| `hook_forces_approval_on_shell` | pre_tool_use blocks |

---

## EU AI Act note

High-risk AI obligations (Aug 2026) require **human oversight** artifacts. Approval journal in Restate + structured logs provides audit trail:
- Who approved
- What action
- When
- Model context snapshot ID (artifact ref)

Document in `docs/DECISIONS.md` ADR-010.

---

## Risks

| Risk | Mitigation |
|------|------------|
| Orphaned awakeable if approve never comes | Timeout + manual resolve via admin UI |
| User approves wrong session | Display full action details in CLI prompt |
| Shared handler resolve race | Single pending approval per session |

## Completion

After Phase 9, the-loop v1 harness is **feature-complete** per master plan. v2 items: HTTP API, A2A, semantic memory, Restate Cloud production.

→ [00-master-plan.md](00-master-plan.md)
