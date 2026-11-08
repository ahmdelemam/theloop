//! `write_todos(todos[])` — full-list replace; rendered into the tail
//! reminder (spec §5.5, §6.1).

use async_trait::async_trait;

use crate::state::TodoItem;
use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

#[derive(Debug, Clone)]
pub struct WriteTodosTool {
    spec: ToolSpec,
}

impl WriteTodosTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "write_todos".to_string(),
            description: "Track the task plan: replaces the full todo list. Each todo has text and status (pending|in_progress|done). Use for multi-step work; keep entries short.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done"]}
                            },
                            "required": ["text", "status"]
                        }
                    }
                }),
                &["todos"],
            ),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            kind: ToolKind::Local,
            timeout: std::time::Duration::from_secs(30),
            max_output_tokens: 2_000,
        };
        Self { spec }
    }
}

impl Default for WriteTodosTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WriteTodosTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let Some(items) = args["todos"].as_array() else {
            return Err(ToolError::Recoverable("`todos` (array) is required".into()));
        };
        let todos: Vec<TodoItem> = items
            .iter()
            .map(|t| TodoItem {
                text: t["text"].as_str().unwrap_or("").to_string(),
                status: t["status"].as_str().unwrap_or("pending").to_string(),
            })
            .collect();
        let n = todos.len();
        ctx.todos.set(todos);
        Ok(ToolOutput::new(format!("updated {n} todos")))
    }
}
