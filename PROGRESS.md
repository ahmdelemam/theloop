# the-loop — implementation progress

Each phase of `plans/` lands as ONE verified PR, stacked on the previous.
Conventions: branch `phase/NN-name` → PR to main → parent verifies independently → merge.
Phase PRs each carry a "Parent verification" section documenting what was re-checked.

## Status

| # | PR | Phase | Status | Tests | Verified |
|---|----|-------|--------|-------|----------|
| 1 | [#1](https://github.com/ahmdelemam/theloop/pull/1) | DataRobot purge → CommandCode gateway | ✅ merged | — (docs) | grep 0 hits; gateway facts re-probed live |
| 2 | [#2](https://github.com/ahmdelemam/theloop/pull/2) | Phase 0 scaffold | ✅ merged | 0 (stubs) | build/test/clippy/fmt; Restate health |
| 3 | [#3](https://github.com/ahmdelemam/theloop/pull/3) | Phase 1 LLM providers | ✅ merged | 28 | wiremock + live gateway (3 env-gated) |
| 4 | [#4](https://github.com/ahmdelemam/theloop/pull/4) | Phase 2 harness core | ✅ merged | 66 | spec §14 conformance (13/14), docker sandbox integration |
| 5 | [#5](https://github.com/ahmdelemam/theloop/pull/5) | Phase 3 Restate session | ✅ merged | 94 | crash recovery, segmentation, live E2E `pong` |
| 6 | [#6](https://github.com/ahmdelemam/theloop/pull/6) | Phase 4 subagents | ✅ merged | 115 | live 7-turn explore run through real gateway |
| 7 | [#7](https://github.com/ahmdelemam/theloop/pull/7) | Phase 5 planner+judge | ✅ merged | 122 | parent gate green; root cause of recovered-work hang documented (fixture seeding + usage folding) |
| 8 | [#8](https://github.com/ahmdelemam/theloop/pull/8) | Phase 6 parallel DAG | ✅ merged | harness lib 29, types 17, restate lib 4, harness integration 23 | waves, worktrees, handoff, artifacts; clippy `-D warnings`. Restate server tests not re-run (no Docker on this machine) |
| 9 | [#9](https://github.com/ahmdelemam/theloop/pull/9) | Phase 7 MCP | ✅ merged | harness lib 37, harness integration 25 (mcp 2) | stdio mock, naming, allowlist, unsafe annotations, deferred search, call timeout; clippy `-D warnings`. HTTP MCP is parsed and refused (stdio is the verified transport). Restate server tests not re-run (no Docker) |
| 10 | [#10](https://github.com/ahmdelemam/theloop/pull/10) | Phase 8 production | ✅ merged | harness lib 43, restate lib 5, sandbox lib 5, cli health 1, harness integration 25 | figment env override, GenAI span fields, metrics, session cap, reaper decision, health, artifact TTL; clippy `-D warnings`. Stdout JSON tracing (no OTLP collector). Docker image and Restate server tests not run (no Docker). `cargo deny` is in CI and was not run locally. Replay evals stay in phase 12 |
| 11 | [#11](https://github.com/ahmdelemam/theloop/pull/11) | Phase 9 HITL | ✅ merged | harness lib 48, restate lib 6, types 17, cli 2, harness integration 25 | awakeable approval path, shared approve (no state write), 24h timeout, rejection observation, session allow list, request_approval, cancel query parser; clippy `-D warnings`. Awakeable/timeout/cancel integration tests not run (no Docker/Restate). Worker approvals stay auto-approve |
| 12 | [#12](https://github.com/ahmdelemam/theloop/pull/12) | Phase 10 GitOps+k3d | ✅ merged | kustomize + kubeconform, 11 valid / 2 skipped CRDs per overlay | local/staging/production overlays, Flux Kustomizations, k3d script, SOPS and ExternalSecret docs. k3d, Flux bootstrap, and image builds not run (no Docker) |
| 13 | [#13](https://github.com/ahmdelemam/theloop/pull/13) | Phase 11 memory | ✅ merged | memory lib 9, harness lib 48, harness integration 25 | file store roundtrip, tenant isolation, fact upsert, idempotent episodes, recall cap, untrusted index, secret redaction; clippy `-D warnings`. Postgres, embeddings, and LLM consolidation not run |
| 14 | [#14](https://github.com/ahmdelemam/theloop/pull/14) | Phase 12 evals | ✅ merged | llm cassette 2, cli eval 3 | replay identity, miss diff, grader exit code, regression threshold, smoke JSONL report; clippy `-D warnings`. Live model suite and Restate session runs not executed |

## Parent-verification findings (fixed before merge)

- **PR #5 (Restate):** three defects the subagent's green run missed — (1) test
  workers died with each `#[tokio::test]` runtime (fixed: dedicated-thread +
  multi-thread-runtime workers); (2) parallel tests raced newest-deployment
  routing (fixed: per-binary test serialization gate); (3) CLI `serve --register`
  posted to the ingress port and registered before listening (fixed: `--admin`
  + serve-first + retry). Also bounded all test HTTP clients (was: 44-minute
  silent hang).
- **PR #6 (subagents):** the child's reported "gateway quirk" was a wire bug —
  tool-result messages were emitted as a nested array inside `messages`
  (`400 Invalid input: expected object, received array`). It survived Phases
  1–3 because mock-LLM tests never validate wire shape and the live test
  stopped at the tool-CALL turn. Fixed: one `{role: tool}` object per result;
  multi-block text joins to a string. Regression: unit + env-gated live
  multi-turn test.
- **PR #7 (planner+judge):** the recovered Phase-5 branch had all 7 planning
  tests hanging (sessions stuck `Running/turn 0`, `usage 0`). Root cause was
  NOT the planner handler — it was the orchestrated `Worker.execute`: the test
  fixture seeded only the `judge` subagent loop, so plan steps (`implement`/
  `explore`) fell back to `QueryLoop::from_config_for_subagent(".")`, read the
  real repo config (wrong `commandcode` provider for the mock session), the
  worker errored, and the session never settled (poll_done timed out). Fixed
  by seeding the worker loops; also folded the synthesis step's token usage
  into the session (planner/judge stay separate services with their own
  budgets).
- Test-infra conventions carried forward: `Worker::start_threaded`,
  `serialize_tests()`, `test_client()` (30s), fresh server per gate run.

## Environment

- Rust 1.99.1 (pinned), edition 2024; macOS arm64.
- Restate 1.6 via `docker compose` (ingress :8080, admin :9070); restate-sdk
  pinned 0.12.0 (ADR-002 matrix).
- LLM: CommandCode gateway (`COMMANDCODE_API_KEY`, env-only) — main
  `deepseek/deepseek-v4-pro`, fast `deepseek/deepseek-v4-flash`.
- Sandbox: Docker backend (colima; `DOCKER_HOST=unix://$HOME/.colima/default/docker.sock`)
  for integration tests, local_fs for unit/live-CLI runs.


---

## Resume instructions (session handoff)

A new session continues from here. Do this in order:

1. **Load the workflow skill**: `skill_view(name='plan-to-stacked-prs')` — it encodes the
   whole procedure (one PR per phase, parent verification gate, delegation
   brief shape, pitfalls). Follow it.
2. **Read this file.** The phase docs in `plans/` through phase 12 are merged.
3. **Environment**: repo at `~/Code/theloop`, Rust 1.99.1 via
   `export PATH="$HOME/.cargo/bin:$PATH"`, Restate 1.6 via
   `docker compose up -d` (ingress :8080, admin :9070),
   `export DOCKER_HOST=unix://$HOME/.colima/default/docker.sock`,
   CommandCode key in `~/.hermes/.env` (`COMMANDCODE_API_KEY`, never print).
4. **Per phase**: dispatch ONE subagent via delegate_task with a brief shaped
   like the ones used so far (self-contained: repo state, files to read, hard
   rules incl. no-DataRobot/determinism/secrets, deliverables mapped to the
   phase's acceptance criteria, REQUIRED test names, exact verification
   commands, the restate test-infra conventions, PR requirements, and the
   `output_schema` `{pr_url, tests_total, verification_notes, deviations}`).
   The child opens the PR and NEVER merges. Parent then: checkout branch →
   DR-grep → own gate (build/test/clippy/fmt on a fresh server) → review
   critical paths vs the phase doc → one acceptance-criterion smoke run →
   update PR body with a "Parent verification" section → merge
   (`gh pr merge N --squash` for noisy branches, `--merge` otherwise).
5. **Mandatory test-infra conventions** (a child WILL reintroduce the old
   races otherwise — spell them out in every brief): workers on dedicated
   threads with multi-thread runtimes (`Worker::start_threaded`); tests that
   register workers hold `serialize_tests().await`; every test HTTP client =
   `test_client()` (30s); fresh Restate between gate runs
   (`docker compose down/up`); NEVER trust a child's single green run.
6. **Known traps already hit** (do not re-debug them): mock-LLM tests don't
   validate wire shape — keep the env-gated live multi-turn test as the
   regression net; `#[tokio::test]` runtimes die with each test; CommandCode
   account has a rolling 5-hour rate limit (a burst of subagent turns can 429
   mid-phase — the work is usually recoverable from the working tree, as in
   Phase 5); bash backticks in `git commit -m` get command-substituted — write
   messages to a file and `commit -F`.
7. **Remaining phases**: none. Phases 0–12 are merged. v2 items (HTTP API, A2A, Postgres memory, live evals) are outside these phase docs.
   Phase docs list exact deliverables + tests; each is its own PR.
8. **Update this file at the end of every phase** (row status, test count,
   verification column) and commit it with or right after the phase PR.

## Phase status detail

- Phases 0-5 merged (PRs #2-#7). Phase 1-3 wire/restate defects found and
  fixed during parent verification are documented in each PR's "Parent
  verification" section — read those before touching those crates.
- Phase 6 merged. `PlanExecutor` waves (Kahn, fixed chunks, one retry of
  failed steps), host git worktrees for parallel writers with a
  `merge-repair` step on conflict, context stages 4–5 (LLM compaction at
  85%, handoff reset after 3 compactions or `handoff_hard_tokens`),
  `ArtifactStore::{write,read,list}`. Stage 6 was already the frozen
  system prompt plus `load_skill`. Docker sandboxes have no host checkout,
  so parallel writers there stay on the shared workspace. Restate
  integration tests were not re-run here (no Docker).
- Phase 7 merged. Stdio MCP via rmcp 3.11 (`config/mcp.yaml`, explicit env
  allowlist, `mcp__{server}__{tool}` names, unsafe annotation defaults,
  `search_tools` above `defer_threshold`, Ctrl-C shutdown). Subagent allow
  globs match at wire time and in policy. HTTP servers are parsed and
  rejected until that transport is verified. `mcp_git_list_tools` (uvx) was
  not added. ADR-008 covers the shared-UID stdio risk.
- Phase 8 merged. `harness.yaml` `limits:` is actually applied (it was
  previously ignored as an unknown field). `THE_LOOP__HARNESS__LIMITS__*`
  overrides it. Chat/tool observations use `gen_ai.*` fields and in-process
  counters, emitted from inside `ctx.run`. `GET /health` on :9090. SIGTERM
  and Ctrl-C shut the worker down without destroying session sandboxes.
  The reaper decides which labelled sandboxes to destroy; it does not call
  Docker from this machine. Images are defined in `Dockerfile` and
  `deploy/sandbox-image/Dockerfile` and were not built here.
- Phase 9 merged. Destructive and `ask` rules suspend on a Restate
  awakeable (`approval_timeout_secs`, default 24h). The shared
  `Session/approve` handler resolves that awakeable and does not write
  state; the exclusive handler clears `pending_approval`. A rejection is
  an `is_error` tool result. `--remember` stores the tool name on the
  session header so a later segment skips the ask. `request_approval` is
  a durable tool. `the-loop cancel` queries the admin API for the
  in-flight invocation. Awakeable, timeout, and cancel integration tests
  were not run (no Docker or Restate). Subagent workers still
  auto-approve. ADR-009.
- Phase 10 merged. Kustomize base plus local, staging, and production
  overlays. Flux Kustomizations live under `deploy/clusters`. `make
  cluster-up` creates the k3d registry and cluster, then bootstraps Flux
  when `GITHUB_TOKEN` is set. Restate chart 1.6.2. Overlays were rendered
  and checked with kubeconform (HelmRelease and OCIRepository skipped; no
  CRDs locally). k3d, Flux, and the GHCR image push were not run (no
  Docker). The sandbox Role is reserved; the binary still has `docker`
  and `local_fs` only.
- Phase 11 merged. `remember`, `recall`, and `search_memory` use a file
  store scoped by tenant and user. Facts upsert by key. Repeating an
  extraction does not append a second episode. Untrusted facts stay out
  of `MEMORY.md`. Postgres, sqlite, Mem0, and Zep are refused at startup.
  No embedding index and no LLM consolidation.
- Phase 12 merged. Cassettes replay a turn from the sha256 of the
  canonical request and name the first differing line on a miss.
  `the-loop eval run` grades a command suite and writes JSONL plus a
  markdown report with pass@1 and a regression note. The smoke suite
  does not call a model. No live suite and no Restate eval run.
