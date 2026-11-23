//! Deferred MCP catalog. Above the threshold the model sees `search_tools`
//! until a query activates matching tools for the rest of the session.

use std::sync::{Arc, Mutex};

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

pub struct DeferredTools {
    catalog: Vec<Arc<dyn Tool>>,
    active: Mutex<Vec<String>>,
}

impl DeferredTools {
    pub fn new(catalog: Vec<Arc<dyn Tool>>) -> Self {
        Self {
            catalog,
            active: Mutex::new(Vec::new()),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        let present = self
            .active
            .lock()
            .expect("deferred tools lock")
            .iter()
            .any(|n| n == name);
        if !present {
            return None;
        }
        self.catalog.iter().find(|t| t.spec().name == name)
    }

    pub fn active_tools(&self) -> Vec<Arc<dyn Tool>> {
        let active = self.active.lock().expect("deferred tools lock");
        self.catalog
            .iter()
            .filter(|t| active.iter().any(|n| n == &t.spec().name))
            .cloned()
            .collect()
    }

    pub fn activate(&self, query: &str) -> Vec<String> {
        let q = query.to_lowercase();
        let mut activated = Vec::new();
        let mut active = self.active.lock().expect("deferred tools lock");
        for tool in &self.catalog {
            let spec = tool.spec();
            let hit = spec.name.to_lowercase().contains(&q)
                || spec.description.to_lowercase().contains(&q);
            if hit && !active.iter().any(|n| n == &spec.name) {
                active.push(spec.name.clone());
                activated.push(spec.name.clone());
            }
        }
        activated
    }
}

pub struct SearchTools {
    spec: ToolSpec,
    deferred: Arc<DeferredTools>,
}

impl SearchTools {
    pub fn new(deferred: Arc<DeferredTools>) -> Self {
        Self {
            spec: ToolSpec {
                name: "search_tools".to_string(),
                description: "Search deferred MCP tools by name or description and enable matches."
                    .to_string(),
                input_schema: schema_object(
                    serde_json::json!({"query": {"type": "string"}}),
                    &["query"],
                ),
                annotations: ToolAnnotations::read_only(),
                kind: ToolKind::Local,
                timeout: std::time::Duration::from_secs(10),
                max_output_tokens: 4_000,
            },
            deferred,
        }
    }
}

#[async_trait::async_trait]
impl Tool for SearchTools {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if query.is_empty() {
            return Err(ToolError::Recoverable("query is required".into()));
        }
        let names = self.deferred.activate(&query);
        Ok(ToolOutput::new(format!("activated: {}", names.join(", "))))
    }
}
