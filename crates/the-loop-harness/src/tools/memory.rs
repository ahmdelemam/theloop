//! `remember`, `recall`, and `search_memory`. The model pulls memory when it
//! needs it. Records stay tool results; they are not copied into the system prompt.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use the_loop_memory::{
    MemoryKind, MemoryRecord, MemoryScope, MemoryStore, RecallOptions, SemanticFact,
};

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

pub struct MemoryHandle {
    pub store: Arc<dyn MemoryStore>,
    pub tenant_id: String,
    pub user_id: String,
}

impl MemoryHandle {
    fn scope(&self, session_id: Option<String>) -> MemoryScope {
        MemoryScope {
            tenant_id: self.tenant_id.clone(),
            user_id: self.user_id.clone(),
            project_id: None,
            session_id,
        }
    }
}

pub struct RememberTool {
    spec: ToolSpec,
    memory: Arc<MemoryHandle>,
}

pub struct RecallTool {
    spec: ToolSpec,
    memory: Arc<MemoryHandle>,
    episodic_only: bool,
}

impl RememberTool {
    pub fn new(memory: Arc<MemoryHandle>) -> Self {
        Self {
            memory,
            spec: ToolSpec {
                name: "remember".into(),
                description: "Save a fact or episode for later sessions. Semantic facts need a key and update in place.".into(),
                input_schema: schema_object(
                    serde_json::json!({
                        "content": {"type": "string"},
                        "kind": {"type": "string", "enum": ["semantic", "episodic", "procedural"]},
                        "key": {"type": "string"},
                        "source": {"type": "string", "enum": ["agent", "untrusted"]}
                    }),
                    &["content", "kind"],
                ),
                annotations: ToolAnnotations {
                    read_only: false,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
                kind: ToolKind::Local,
                timeout: std::time::Duration::from_secs(10),
                max_output_tokens: 500,
            },
        }
    }
}

impl RecallTool {
    pub fn new(memory: Arc<MemoryHandle>, episodic_only: bool) -> Self {
        let name = if episodic_only {
            "search_memory"
        } else {
            "recall"
        };
        let description = if episodic_only {
            "Search past episodes by words or an exact identifier."
        } else {
            "Search remembered facts and episodes. Returns the closest matches."
        };
        Self {
            memory,
            episodic_only,
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                input_schema: schema_object(
                    serde_json::json!({
                        "query": {"type": "string"}
                    }),
                    &["query"],
                ),
                annotations: ToolAnnotations::read_only(),
                kind: ToolKind::Local,
                timeout: std::time::Duration::from_secs(10),
                max_output_tokens: 2_000,
            },
        }
    }
}

fn text_field<'a>(args: &'a serde_json::Value, name: &str) -> &'a str {
    args.get(name).and_then(|v| v.as_str()).unwrap_or("").trim()
}

#[async_trait]
impl Tool for RememberTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let content = text_field(&args, "content").to_string();
        if content.is_empty() {
            return Err(ToolError::Recoverable("content is required".into()));
        }
        let source = match text_field(&args, "source") {
            "untrusted" => "untrusted",
            _ => "agent",
        };
        let scope = self.memory.scope(Some(ctx.session_id.clone()));
        match text_field(&args, "kind") {
            "semantic" => {
                let key = text_field(&args, "key").to_string();
                if key.is_empty() {
                    return Err(ToolError::Recoverable("key is required".into()));
                }
                self.memory
                    .store
                    .upsert_semantic_fact(
                        &scope,
                        SemanticFact {
                            key: key.clone(),
                            content,
                            source: source.into(),
                        },
                    )
                    .await
                    .map_err(|e| ToolError::Recoverable(e.to_string()))?;
                Ok(ToolOutput::new(format!("remembered {key}")))
            }
            "procedural" => {
                let key = text_field(&args, "key").to_string();
                if key.is_empty() {
                    return Err(ToolError::Recoverable("key is required".into()));
                }
                self.memory
                    .store
                    .remember(
                        &scope,
                        MemoryRecord {
                            id: String::new(),
                            kind: MemoryKind::Procedural,
                            key: Some(key.clone()),
                            content,
                            source: source.into(),
                            project_id: None,
                            session_id: Some(ctx.session_id.clone()),
                            created_at: DateTime::<Utc>::UNIX_EPOCH,
                        },
                    )
                    .await
                    .map_err(|e| ToolError::Recoverable(e.to_string()))?;
                Ok(ToolOutput::new(format!("remembered {key}")))
            }
            "episodic" => {
                self.memory
                    .store
                    .remember(
                        &scope,
                        MemoryRecord {
                            id: String::new(),
                            kind: MemoryKind::Episodic,
                            key: None,
                            content,
                            source: source.into(),
                            project_id: None,
                            session_id: Some(ctx.session_id.clone()),
                            created_at: DateTime::<Utc>::UNIX_EPOCH,
                        },
                    )
                    .await
                    .map_err(|e| ToolError::Recoverable(e.to_string()))?;
                Ok(ToolOutput::new("remembered episode"))
            }
            other => Err(ToolError::Recoverable(format!("unknown kind {other}"))),
        }
    }
}

#[async_trait]
impl Tool for RecallTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let query = text_field(&args, "query");
        if query.is_empty() {
            return Err(ToolError::Recoverable("query is required".into()));
        }
        // Cross-session for this tenant and user.
        let _ = ctx;
        let scope = self.memory.scope(None);
        let hits = self
            .memory
            .store
            .recall(
                &scope,
                query,
                RecallOptions {
                    top_k: 8,
                    max_tokens: 2_000,
                    kind: self.episodic_only.then_some(MemoryKind::Episodic),
                },
            )
            .await
            .map_err(|e| ToolError::Recoverable(e.to_string()))?;
        if hits.is_empty() {
            return Ok(ToolOutput::new("no matching memory"));
        }
        let text = hits
            .iter()
            .map(|hit| {
                let key = hit.key.as_deref().unwrap_or("-");
                format!("{key}: {}", hit.content)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput::new(text))
    }
}
