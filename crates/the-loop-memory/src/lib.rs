//! File-backed agent memory. Postgres, sqlite, Mem0, and Zep are named in
//! config and refused here: this crate only ships the store the tests run.

mod factory;
mod file;
mod types;

pub use factory::{OpenedMemory, open_config};
pub use file::FileMemoryStore;
pub use types::{
    EpisodeRecord, MemoryError, MemoryKind, MemoryRecord, MemoryScope, MemoryStore,
    MemoryWriteAction, RecallOptions, SemanticFact, apply_extraction,
};
