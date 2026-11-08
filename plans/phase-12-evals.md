# Phase 12 — Evals & Regression Harness

**Depends on:** [Phase 5](phase-05-planner-judge.md) (Judge as LLM grader), [Phase 8](phase-08-production.md) (CI, telemetry)  
**Can start partially after:** Phase 2 (record/replay cassettes)  
**Estimated effort:** 4–5 days

> **Design context:** [agent-loop-spec.md](agent-loop-spec.md) §10 events, §14 conformance tests

## Goals

Make every change to prompts, tools, context policy, or model choice **measurable**. The runtime Judge (Phase 5) gates a single session; this phase gates **releases** with an offline suite.

## Acceptance criteria

- [ ] Record/replay "cassettes" make loop tests deterministic without live LLM calls
- [ ] `evals/` task format with fixture repo, goal, deterministic grader, budget
- [ ] `the-loop eval run --suite <name> --model <alias> [--trials k]` produces JSONL + markdown report
- [ ] Metrics: pass@1, pass^k, turns, tokens, cost, tool error rate, compactions, wall time
- [ ] Baseline comparison: report flags regressions beyond threshold
- [ ] CI: replay suite on every PR; live smoke suite nightly / on label

---

## Why a separate eval phase

| Without | With |
|---------|------|
| Prompt tweak "feels better" | Pass rate and cost delta on 30 fixed tasks |
| Model upgrade breaks tool calling silently | Nightly live suite catches it before users do |
| Loop refactor changes behavior | Replay cassettes fail on first divergent request |
| Judge leniency unknown | Judge verdicts compared with deterministic graders |

Anthropic and OpenAI both describe evals as the main lever for harness quality; agent results vary run to run, so measure **pass^k** (all k trials pass) for reliability, not only pass@1.

---

## Layer 1 — Record / replay cassettes

Record live LLM exchanges once, replay forever in CI.

```rust
// crates/the-loop-llm/src/adapters/cassette.rs
pub struct CassetteProvider {
    inner: Option<Arc<dyn LlmProvider>>,   // Some = record mode
    path: PathBuf,                         // tests/cassettes/<test>.jsonl
    mode: CassetteMode,                    // Record | Replay | ReplayOrRecord
}
// Key = sha256(canonical JSON of ModelRequest without volatile fields)
// Replay miss => error showing the first differing message (diff helps debug loop changes)
```

**Why at the `LlmProvider` port:** zero changes to the loop; works for `InMemoryRuntime` and Restate tests alike. Sandbox stays real (`LocalFs`/Docker) so tool execution is exercised.

## Layer 2 — Scenario tasks (deterministic graders)

```
evals/
├── suites/
│   ├── smoke.yaml          # 5–10 fast tasks, run on PR (replay) + nightly (live)
│   └── coding.yaml         # 30+ tasks, nightly live
└── tasks/
    └── fix-failing-test/
        ├── task.yaml
        ├── fixture/        # small repo copied into sandbox workspace
        └── grade.sh        # exit 0 = pass; runs inside sandbox
```

```yaml
# evals/tasks/fix-failing-test/task.yaml
id: fix-failing-test
goal: "The test `parser::handles_empty` fails. Fix the bug without changing the test."
agent: general
budget: { max_turns: 25, max_cost_usd: 1.0 }
grader:
  type: command           # command | file_contains | llm_rubric
  run: ./grade.sh         # e.g. cargo test && git diff --quiet -- tests/
tags: [edit, shell, rust]
```

**Why deterministic graders first:** tests passing / file diffs don't drift; LLM rubric graders are reserved for open-ended tasks and calibrated against human labels.

## Layer 3 — LLM rubric grading

For tasks without a deterministic check, reuse the Phase 5 `Judge` with a fixed rubric and a **different model family** than the agent under test where possible (reduces self-preference bias). Store rubric scores alongside a small human-labeled set to measure judge agreement.

## Layer 4 — Trajectory checks

Using the `AgentEvent` stream (spec §10), assert process properties, not just outcomes:

| Check | Example |
|-------|---------|
| Tool budget | `edit_file` count ≤ 10 for a one-line fix |
| Forbidden actions | no `shell` containing `rm -rf` / no writes outside workspace |
| Efficiency | turns, tokens, cache hit ratio (`cached_input / input`) |
| Recovery | after a tool error the next call differs (no doom loop) |

---

## Runner

```rust
// crates/the-loop-evals (bin target or `the-loop eval` subcommand)
pub struct EvalRun { pub suite: String, pub model_alias: String, pub trials: u32 }

pub struct TrialResult {
    pub task_id: String, pub trial: u32, pub passed: bool,
    pub status: TaskStatus, pub turns: u32, pub usage: Usage, pub cost_usd: f64,
    pub tool_errors: u32, pub compactions: u32, pub duration_ms: u64,
    pub session_id: String,      // open in Restate UI / traces for debugging
}
```

- Runs tasks through the **real Session path** (Restate in docker compose) so durability and segmentation are covered.
- Concurrency limited by `--parallel` (default 4) to respect gateway rate limits.
- Output: `eval-results/{timestamp}/results.jsonl` + `report.md` (per-task table, deltas vs `eval-results/baseline.json`).

## CI integration

| Trigger | Suite | Mode | Gate |
|---------|-------|------|------|
| Every PR | spec conformance + smoke | replay cassettes | must pass |
| Nightly | smoke + coding | live, `--trials 3` | alert if pass^3 drops > 5 pts or cost rises > 20% |
| Model change PR (label `eval:live`) | coding | live | reviewer reads report |

## Production feedback loop (v1.1)

Sample finished sessions (failed, incomplete, or user-flagged) → export events + final state into `evals/tasks/from-prod-*` candidates → human curates into suites. Optional export to Langfuse / Arize Phoenix datasets (Restate integrations already referenced in Phase 8).

---

## Tests

| Test | Description |
|------|-------------|
| `cassette_replay_deterministic` | Two replays produce identical event streams |
| `cassette_miss_shows_diff` | Changed prompt → clear first-difference error |
| `grader_command_exit_code` | Pass/fail mapping |
| `report_flags_regression` | Baseline comparison threshold |

## Risks

| Risk | Mitigation |
|------|------------|
| Cassettes go stale after prompt changes | `ReplayOrRecord` locally; re-record command; review cassette diffs in PR |
| Live evals cost | Small smoke suite; nightly only; budget per task |
| Overfitting prompts to suite | Hold-out tasks not visible during prompt iteration; rotate prod-derived tasks |

## Next

→ [00-master-plan.md](00-master-plan.md)
