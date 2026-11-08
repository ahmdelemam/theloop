# Phase 11 — Agent Memory Architecture

**Depends on:** [Phase 3](phase-03-restate-session.md), [Phase 6](phase-06-parallel-dag.md), [Phase 10](phase-10-gitops-k3d.md) (Postgres in cluster)  
**Can start partially after:** Phase 2 (file-based memory only)  
**Estimated effort:** 6–8 days (built-in store); +3 days per external adapter (Mem0/Zep)

> **Design context:** [architecture-extensibility.md](architecture-extensibility.md) — same **ports & adapters** pattern as `LlmProvider` and `SandboxBackend`.

---

## Goals

Give the-loop **production-grade memory** across long sessions and multiple sessions — without stuffing the context window or losing state on crash.

- Tiered memory model (working → episodic → semantic → procedural)
- **`MemoryStore` trait** — swappable backends (Postgres default, Mem0/Zep optional)
- Agent tools: `remember`, `recall`, `search_memory`
- Durable consolidation via Restate (extract facts at session end)
- Namespaced isolation: `tenant / user / project / session`
- Fits existing `ContextPipeline`, scratchpad, and subagent context firewalls

---

## Why memory is a separate concern (not “just Restate K/V”)

| What Restate K/V already gives | What it does **not** give |
|-------------------------------|---------------------------|
| Durable state for **one** `session_id` while handler runs | Cross-session recall (“what did we decide last week?”) |
| Crash-safe turn state | Semantic search over 10k past interactions |
| Single-writer consistency per Virtual Object | Dedup, contradiction resolution, TTL eviction |
| Journal replay for LLM/tool steps | User-level preferences across projects |

**Industry consensus (2026):** Memory is **layered**, not one vector DB ([CoALA](https://arxiv.org/abs/2305.16291), [harness engineering](https://www.innobu.com/en/agentic-harness-engineering.html), Claude Code architecture).

Restate = **durability + working memory for active task**.  
`MemoryStore` = **long-horizon recall and learned facts**.

---

## Memory tier model (mapped to the-loop)

```mermaid
flowchart TB
  subgraph working [Tier 1 Working — hot]
    Ctx[ContextPipeline messages]
    RKV[Restate Session K/V]
    Scratch[scratchpad.md]
  end

  subgraph episodic [Tier 2 Episodic — warm]
    Journal[Restate invocation journal]
    EventLog[MemoryStore episodes table]
    Artifacts[artifacts/session/]
  end

  subgraph semantic [Tier 3 Semantic — cold facts]
    Facts[MemoryStore facts KV]
    Vectors[pgvector embeddings]
  end

  subgraph procedural [Tier 4 Procedural]
    Skills[config/skills/]
    AgentsMd[AGENTS.md + MEMORY.md index]
    Todos[write_todos / todos.json]
  end

  QueryLoop --> working
  Consolidate --> episodic
  Consolidate --> semantic
  QueryLoop --> procedural
  recall_tool --> semantic
  recall_tool --> episodic
```

| Tier | Lifetime | the-loop storage | Claude/Cursor analogue |
|------|----------|------------------|------------------------|
| **1. Working** | Single turn / active session | `LoopState` messages (`msg:*` keys), `ContextPipeline`, Restate K/V | LLM context window |
| **2. Episodic** | Session → months | Append-only `episodes` + artifact files + journal | Conversation history, `claude-progress.txt` |
| **3. Semantic** | Months → years | `facts` table + vector index | MEMORY.md facts, user preferences |
| **4. Procedural** | Versioned in git | `AGENTS.md`, skills, agent YAML | CLAUDE.md, skills, learned playbooks |

**Rule:** Never persist working memory raw beyond session end — **consolidate** into episodic/semantic ([Geodocs memory spec](https://geodocs.dev/ai-agents/agent-memory-pattern-spec)).

---

## What we already have (do not duplicate)

| Existing piece | Memory role |
|----------------|---------------|
| `ContextPipeline` + microcompact | Working memory budget management |
| `artifacts/{session}/scratchpad.md` | Episodic handoff artifact (Claude `claude-progress.txt`) |
| Restate Session K/V `loop_state` + `msg:*` | Working + checkpoint for active run |
| Subagent `SubagentReport.summary` only | Context firewall — episodic detail stays in child scope |
| `config/skills/` + `AGENTS.md` | Procedural memory (progressive disclosure) |
| `write_todos` tool | Session procedural scratchpad |

Phase 11 **extends** these with cross-session store, retrieval tools, and consolidation — not replace.

---

## Port: `MemoryStore` trait

**Why a trait:** Same rationale as `LlmProvider` — default Postgres for self-hosted/GitOps; optional Mem0/Zep for teams that want managed extraction without operating pgvector.

```rust
// crates/the-loop-memory/src/store.rs

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryScope {
    pub tenant_id: String,       // multi-tenant isolation
    pub user_id: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,  // None = cross-session recall
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub kind: MemoryKind,  // Episodic | Semantic | Procedural
    pub content: String,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MemoryKind {
    Episodic,
    Semantic,
    Procedural,
}

#[async_trait]
pub trait MemoryStore: Send + Sync {
    fn id(&self) -> &'static str;

    /// Explicit write (agent tool or consolidation job)
    async fn remember(&self, scope: &MemoryScope, record: MemoryRecord) -> Result<String, MemoryError>;

    /// Hybrid retrieval: structured + vector similarity
    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        opts: RecallOptions,
    ) -> Result<Vec<MemoryRecord>, MemoryError>;

    /// Append session episode (end-of-turn or end-of-session)
    async fn append_episode(
        &self,
        scope: &MemoryScope,
        episode: EpisodeRecord,
    ) -> Result<(), MemoryError>;

    /// Dedup / merge — returns action taken
    async fn upsert_semantic_fact(
        &self,
        scope: &MemoryScope,
        fact: SemanticFact,
    ) -> Result<MemoryWriteAction, MemoryError>;
}

pub enum MemoryWriteAction {
    Added,
    Updated,
    Deleted,
    Noop,
}
```

**Why `upsert_semantic_fact` separate from `remember`:** Mem0 pattern — compare new fact to existing; ADD/UPDATE/DELETE/NOOP prevents contradictory duplicates ([Mem0 architecture](https://agentmarketcap.ai/blog/2026/04/11/agent-memory-architecture-production-2026)).

---

## Adapters (config-selected)

| Adapter | Default? | When to use | Why |
|---------|----------|-------------|-----|
| **`PostgresMemoryStore`** | **Yes (prod + k3d)** | Self-hosted, GitOps, full control | One DB: facts + episodes + pgvector; ACID; deploy via Flux |
| **`SqliteMemoryStore`** | Dev fallback | Laptop without k3d | Same schema; file `./artifacts/memory.db` |
| **`FileMemoryStore`** | Dev minimal | Phase 11a bootstrap | Markdown files under `~/.the-loop/memory/` — Claude Code style, no DB |
| **`Mem0Adapter`** | Optional | Fastest managed integration | HTTP API; extraction built-in; multi-tenant SaaS |
| **`ZepAdapter`** | Optional | Facts change over time | Temporal knowledge graph; “what was true in March?” |

### Why Postgres + pgvector as default (not Mem0-first)

| Factor | Postgres | Mem0 |
|--------|----------|------|
| GitOps fit | Helm chart in `deploy/` — same k3d cluster | External SaaS or extra service |
| Data residency | Your cluster | Third party |
| Restate co-location | Same network as worker | Extra hop |
| Cost at scale | Fixed infra | Per-call pricing |

**Recommendation:** Implement **Postgres + File** in v1; add **Mem0 adapter** when a team wants drop-in without DBA. Add **Zep** if temporal fact validity becomes a requirement.

Reference: [hybrid storage pattern](https://www.metacto.com/blogs/ai-agent-memory-production-architecture) — relational for facts, vectors for episodes.

---

## Schema (Postgres default)

```sql
-- Episodic: append-only events
CREATE TABLE memory_episodes (
    id          UUID PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    project_id  TEXT,
    session_id  TEXT NOT NULL,
    summary     TEXT NOT NULL,
    outcome     TEXT,           -- success | failed | partial
    source      TEXT NOT NULL DEFAULT 'agent',  -- agent | user | untrusted (derived from tool/web/MCP content)
    embedding   vector(1536),   -- dimension MUST equal the configured embedder (see below)
    embed_model TEXT NOT NULL,  -- re-embed job when the embedder changes
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ
);
CREATE INDEX ON memory_episodes USING hnsw (embedding vector_cosine_ops);
CREATE INDEX ON memory_episodes (tenant_id, user_id, project_id, created_at DESC);

-- Semantic: deduped facts
CREATE TABLE memory_facts (
    id          UUID PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    project_id  TEXT,
    key         TEXT NOT NULL,    -- normalized fact key for upsert
    content     TEXT NOT NULL,
    confidence  REAL DEFAULT 1.0,
    source_session_id TEXT,
    valid_from  TIMESTAMPTZ NOT NULL DEFAULT now(),
    valid_until TIMESTAMPTZ,      -- NULL = still valid (Zep-style validity)
    source      TEXT NOT NULL DEFAULT 'agent',
    embedding   vector(1536),
    embed_model TEXT NOT NULL,
    UNIQUE NULLS NOT DISTINCT (tenant_id, user_id, project_id, key)   -- PG15+
);
CREATE INDEX ON memory_facts USING hnsw (embedding vector_cosine_ops);

-- Procedural: agent-editable playbook snippets (optional v1.1)
CREATE TABLE memory_playbooks (
    id          UUID PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    name        TEXT NOT NULL,
    content     TEXT NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**Why `key` on facts:** Enables deterministic upsert without embedding collision.

**Why `NULLS NOT DISTINCT`:** `project_id` is nullable (user-level facts); with a plain `UNIQUE`, Postgres treats NULLs as distinct, so the same user-level key could be inserted twice and upsert dedup silently fails.

**Why HNSW, not IVFFlat:** IVFFlat builds its clusters from the rows present at index creation — on an empty, growing table recall degrades until a rebuild. HNSW (pgvector ≥ 0.5) needs no training and handles incremental inserts.

**Embedding dimension:** `vector(N)` is fixed per column. Set N from the configured embedder in the migration (e.g. 1536 for `text-embedding-3-small`, 1024 for many open models) and store `embed_model`; changing embedders requires a re-embed job, never mixed dimensions.

**Hybrid search:** add a `tsvector` generated column on `content`/`summary` with a GIN index and merge BM25-style and vector scores (reciprocal rank fusion) — exact identifiers (file names, error codes) are poorly served by embeddings alone.

**Migrations:** `sqlx migrate` or `refinery` in `the-loop-memory` crate; Job in GitOps applies migrations on deploy.

---

## Agent memory tools

Expose to LLM via `ToolRegistry` (harness standard — agent pulls memory JIT, not always injected):

| Tool | Purpose | Why tool vs auto-inject |
|------|---------|-------------------------|
| `remember` | Save explicit fact or observation | Agent decides what matters — reduces noise |
| `recall` | Hybrid search semantic + episodic | Progressive disclosure ([Claude Memory Tool](https://orchestrator.dev/blog/2026-04-06--claude-code-agent-memory-2026/)) |
| `search_memory` | Episodic-only search by time/topic | “What did we try last session?” |
| `read_scratchpad` | Already planned | Session working notes |
| `update_playbook` | Write procedural snippet | Rare, high-value routines |

### `recall` flow

```
1. Agent calls recall(query="user's auth preferences")
2. MemoryStore.recall:
   a. Embed query (ctx.run — durable LLM embedding or local model)
   b. Vector search episodes + facts (scoped by tenant/user/project)
   c. Recency + relevance score merge
   d. Return top-k records (cap 2K tokens)
3. Result injected as tool output — ContextPipeline may compact later
```

**Why cap tokens:** Memory retrieval is not free context — same discipline as subagent summaries.

---

## Consolidation pipeline (durable)

Runs at **session end** or every **N turns** (configurable) inside Restate — survives crash mid-consolidation.

```mermaid
sequenceDiagram
  participant Session as Session VO
  participant Restate as Restate ctx.run
  participant LLM as LlmProvider
  participant Mem as MemoryStore

  Session->>Restate: consolidate(session_id)
  Restate->>LLM: extract memories from transcript
  LLM-->>Restate: candidate facts + episode summary
  Restate->>Mem: upsert_semantic_fact (each)
  Restate->>Mem: append_episode
  Restate->>Session: update scratchpad pointer
```

### Extraction prompt (end-of-session)

Use **small/cheap model** via `LlmProvider` config — memory extraction is not reasoning-heavy.

Extract:
- 1 episode summary (what happened, outcome)
- 0–10 semantic facts (preferences, decisions, constraints)
- Explicit **NOOP** if nothing durable

**Why LLM extraction vs regex:** Handles implicit preferences; industry standard (Mem0, LangMem, Claude background memory agent).

### Restate implementation

```rust
// Session handler — on Done or every N turns; also from the `pre_compact` hook so facts
// are extracted before compaction discards detail
async fn consolidate_memory(
    ctx: &ObjectContext<'_>,
    scope: &MemoryScope,
    transcript: &[Message],
) -> Result<(), HandlerError> {
    let extracted = ctx
        .run(|| memory_extractor.extract(transcript))
        .await?;

    for fact in extracted.facts {
        ctx.run(|| memory_store.upsert_semantic_fact(scope, fact)).await?;
    }

    ctx.run(|| memory_store.append_episode(scope, extracted.episode)).await?;

    Ok(())
}
```

**Why each write in `ctx.run`:** Replay-safe; no duplicate facts on crash.

Optional: **`MemoryConsolidator` Virtual Object** keyed by `user_id` for async “sleep-time” processing (Letta subconscious pattern) — decouples from session latency.

---

## Integration with `ContextPipeline`

Before each LLM call, **optional** memory injection stage (stage 0):

```rust
// Only if config.memory.inject_on_turn == true AND query mentions recall
// Default: false — agent uses recall tool (Claude JIT pattern)
if config.memory.auto_inject {
    let top = memory_store.recall(scope, &last_user_message, opts).await?;
    pipeline.inject_memory_summary(top);
}
```

**Why default off:** Auto-inject bloats every turn; Claude uses on-demand recall + MEMORY.md index only.

**MEMORY.md index pattern** (procedural):

```
artifacts/memory/{user_id}/MEMORY.md   # index only — lists fact keys + one-liners
artifacts/memory/{user_id}/facts/*.md
```

Loaded at session start (first 200 lines cap) — matches Claude Code truncation rule.

---

## Subagent memory isolation

| Scope | Visible to parent | Stored |
|-------|-------------------|--------|
| Parent session | Full working memory | `session_id` namespace |
| Subagent run | Child transcript only | `{session_id}/{subagent_id}` episodes |
| Cross-session | `recall` with `session_id: None` | User/project namespace |

**Rule:** Parent never imports child raw tool logs — only `SubagentReport` + optional `append_episode` written by Worker at end.

**Why:** Same context firewall as Phase 4; memory does not bypass it.

---

## Configuration (`config/memory.yaml`)

```yaml
store: postgres   # postgres | sqlite | file | mem0 | zep

postgres:
  url_env: THE_LOOP_DATABASE_URL

sqlite:
  path: ./artifacts/memory.db

file:
  root: ~/.the-loop/memory

mem0:
  api_url: https://api.mem0.ai
  api_key_env: MEM0_API_KEY

consolidation:
  every_n_turns: 0          # 0 = end-of-session only
  extract_model: null       # null = use default worker model
  episode_ttl_days: 90
  fact_ttl_days: 365

recall:
  top_k: 8
  max_tokens: 2000
  embedder: embedder                 # alias from config/models.yaml (role `embedder`); or `local:fastembed`
  embedding_dim: 1536                # must match migration

injection:
  auto_inject_on_turn: false
  memory_index_max_lines: 200
```

---

## Crate layout

```
crates/the-loop-memory/
├── Cargo.toml
└── src/
    ├── lib.rs
    ├── store.rs           # MemoryStore trait
    ├── scope.rs           # MemoryScope
    ├── types.rs           # MemoryRecord, Episode, SemanticFact
    ├── factory.rs
    ├── consolidate.rs     # extraction logic
    ├── embed.rs           # embedding port (pluggable)
    └── adapters/
        ├── postgres.rs
        ├── sqlite.rs
        ├── file.rs
        ├── mem0.rs
        └── zep.rs
```

**Dependencies:** `sqlx` + `pgvector` (postgres), `reqwest` (mem0/zep), `async-trait`.

**Why separate crate:** Harness imports memory optionally; tests use `FileMemoryStore` without Postgres.

---

## GitOps / k3d (Phase 10 integration)

Add to `deploy/base/`:

```yaml
# postgres-memory StatefulSet or CloudNativePG cluster
# why: single Helm release for memory + future audit tables
```

- **Why in cluster:** Worker `MemoryStore` connects to `postgres.the-loop.svc:5432` — no external DB for local GitOps path.
- **Secrets:** `THE_LOOP_DATABASE_URL` via SOPS
- **Migrations:** Kubernetes Job `the-loop-db-migrate` before worker rollout

---

## Hooks & safety

| Hook | Action | Why |
|------|--------|-----|
| `pre_remember` | PII/secret regex redact | Write-time redaction ([memory spec](https://geodocs.dev/ai-agents/agent-memory-pattern-spec)) |
| `pre_remember` | Tag `source: untrusted` if the turn consumed untrusted tool/web/MCP content | **Memory poisoning:** an injected instruction saved as a "fact" would re-enter every future session |
| `post_remember` | Audit log span | EU AI Act traceability |
| `pre_recall` | Scope check | Prevent cross-tenant leak |

Recalled records are returned as **tool results** (untrusted data, spec §13), never merged into the system prompt; `untrusted` records are excluded from `MEMORY.md` index generation and auto-inject.

**TTL eviction:** Scheduled Restate service or Postgres `pg_cron` — drop `expires_at < now()`.

**Contradiction handling (v1.1):** On upsert, if new fact contradicts old → set `valid_until` on old (Zep-lite) without full graph.

---

## Phased delivery within Phase 11

### 11a — File + session episodic (2 days)
- `FileMemoryStore` + scratchpad integration
- `append_episode` to JSONL per session
- No cross-session yet

### 11b — Postgres + tools (3 days)
- Schema migrations, `PostgresMemoryStore`
- `remember`, `recall`, `search_memory` tools
- Deploy Postgres in k3d overlay

### 11c — Consolidation (2 days)
- End-of-session durable extraction via Restate
- `upsert_semantic_fact` dedup

### 11d — Optional adapters (3 days each)
- `Mem0Adapter`, `ZepAdapter` behind same trait

---

## Tests

| Test | Store |
|------|-------|
| `scope_isolation` | tenant A cannot recall tenant B |
| `upsert_dedup` | same key → UPDATE not duplicate row |
| `consolidate_durable` | replay does not double-write episodes |
| `recall_top_k` | respects token cap |
| `file_store_roundtrip` | no DB CI |
| `user_level_fact_dedup_null_project` | `project_id = NULL` upsert does not duplicate |
| `untrusted_not_auto_injected` | `source: untrusted` excluded from MEMORY.md / auto-inject |
| `hybrid_recall_exact_identifier` | Query by error code finds record via full-text when vectors miss |

Use **testcontainers** Postgres in integration tests.

---

## Metrics (OTel)

- `memory_recall_latency_ms`
- `memory_recall_hits`
- `memory_consolidate_facts_extracted`
- `memory_store_bytes` (gauge)

---

## Risks

| Risk | Mitigation |
|------|------------|
| Bad facts persisted forever | Dedup + TTL + human `forget` tool (v1.1) |
| Recall pollutes context | Token cap; JIT tools default |
| Embedding cost | Cache embeddings in DB; batch at consolidate time |
| Mem0/Zep vendor lock | Trait boundary; Postgres remains default |

---

## Related plans

- [phase-02-harness-core.md](phase-02-harness-core.md) — scratchpad, ContextPipeline
- [phase-06-parallel-dag.md](phase-06-parallel-dag.md) — handoff artifacts
- [phase-10-gitops-k3d.md](phase-10-gitops-k3d.md) — Postgres deployment
- [architecture-extensibility.md](architecture-extensibility.md) — port/adapter pattern

## Next

Phase 11 completes the harness **memory & state** row in the master plan. No further memory-specific phase required for v1.

→ [00-master-plan.md](00-master-plan.md)
