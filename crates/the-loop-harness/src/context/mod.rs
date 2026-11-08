//! Context pipeline stages 1–3 (phase-02 plan; spec §6).
//!
//! Stage 1: budget check (provider usage + chars/4 delta estimate).
//! Stage 2: tool-result clearing (microcompact) — stubs in batches.
//! Stage 3: scratchpad flush + tail reminder on the newest message (never
//! the system prompt — that stays byte-stable across turns).
//!
//! LLM compaction (Phase 6) is deliberately absent.

pub mod budget;
pub mod compact;
pub mod pipeline;

pub use budget::TokenBudget;
pub use pipeline::ContextPipeline;
