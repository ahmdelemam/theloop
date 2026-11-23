//! Context pipeline (spec §6).
//!
//! Stages 1–3 run inside [`ContextPipeline::prepare`] (phase 2): budget
//! check, tool-result clearing, scratchpad flush + tail reminder.
//! Stages 4–5 run in [`ContextPipeline::maybe_shrink`] before `prepare`
//! (phase 6): LLM compaction at 85%, handoff reset after three compactions
//! or the hard token limit. Stage 6 is the frozen system prompt (skills
//! index only) plus `load_skill` — bodies are never copied into the prompt.

pub mod budget;
pub mod compact;
pub mod handoff;
pub mod pipeline;

pub use budget::TokenBudget;
pub use handoff::{ContextHandoff, apply_handoff};
pub use pipeline::ContextPipeline;
