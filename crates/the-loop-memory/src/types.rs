use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory: {0}")]
    Message(String),
    #[error("memory store `{0}` is not implemented")]
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScope {
    pub tenant_id: String,
    pub user_id: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Episodic,
    Semantic,
    Procedural,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub kind: MemoryKind,
    pub key: Option<String>,
    pub content: String,
    pub source: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticFact {
    pub key: String,
    pub content: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeRecord {
    pub id: String,
    pub summary: String,
    pub session_id: String,
    pub source: String,
}

#[derive(Debug, Clone, Copy)]
pub struct RecallOptions {
    pub top_k: usize,
    pub max_tokens: usize,
    pub kind: Option<MemoryKind>,
}

impl Default for RecallOptions {
    fn default() -> Self {
        Self {
            top_k: 8,
            max_tokens: 2_000,
            kind: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryWriteAction {
    Added,
    Updated,
    Noop,
}

#[async_trait]
pub trait MemoryStore: Send + Sync {
    fn id(&self) -> &'static str;

    async fn remember(
        &self,
        scope: &MemoryScope,
        record: MemoryRecord,
    ) -> Result<String, MemoryError>;

    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        opts: RecallOptions,
    ) -> Result<Vec<MemoryRecord>, MemoryError>;

    async fn append_episode(
        &self,
        scope: &MemoryScope,
        episode: EpisodeRecord,
    ) -> Result<(), MemoryError>;

    async fn upsert_semantic_fact(
        &self,
        scope: &MemoryScope,
        fact: SemanticFact,
    ) -> Result<MemoryWriteAction, MemoryError>;

    /// Index lines a session may load. Untrusted records are omitted.
    fn memory_index(&self, scope: &MemoryScope) -> Result<String, MemoryError>;
}

/// Write extracted facts and one episode. A second call with the same
/// episode id does not append another episode; facts upsert in place.
pub async fn apply_extraction(
    store: &dyn MemoryStore,
    scope: &MemoryScope,
    episode: EpisodeRecord,
    facts: &[SemanticFact],
) -> Result<(), MemoryError> {
    for fact in facts {
        store.upsert_semantic_fact(scope, fact.clone()).await?;
    }
    store.append_episode(scope, episode).await
}
