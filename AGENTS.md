# AGENTS.md — instructions for agents working in this repo

- Build: `cargo build --workspace` · Test: `cargo test --workspace`
- Lint: `cargo clippy --workspace -- -D warnings`
- LLM access only through the `LlmProvider` trait (CommandCode gateway is the
  default adapter — never call a vendor SDK directly).
- Loop behavior must conform to `plans/agent-loop-spec.md`; never introduce a
  second loop implementation.
- No `Utc::now()` / `Uuid::new_v4()` / unordered-map iteration in loop or
  handler code paths — determinism is required for replay (spec §8).
- Never commit secrets. Provider credentials are env-only (`*_env` indirection
  in config YAML).
- Implement phases in `plans/` order; each phase is its own PR.
- Subagent tools must use allowlists (spec §13).
