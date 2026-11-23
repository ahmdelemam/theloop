//! Shared call/render helpers so the client and the tool do not import each other.

use std::time::Duration;

use rmcp::RoleClient;
use rmcp::model::CallToolRequestParams;
use rmcp::service::Peer;

use crate::mcp::names::tool_name_matches;
use crate::tools::spec::ToolAnnotations;

pub fn map_annotations(hints: Option<&rmcp::model::ToolAnnotations>) -> ToolAnnotations {
    match hints {
        None => ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        Some(h) => ToolAnnotations {
            read_only: h.read_only_hint.unwrap_or(false),
            destructive: h.destructive_hint.unwrap_or(true),
            idempotent: h.idempotent_hint.unwrap_or(false),
            open_world: h.open_world_hint.unwrap_or(true),
        },
    }
}

pub fn render_tool_result(result: &rmcp::model::CallToolResult) -> (String, bool) {
    let is_error = result.is_error.unwrap_or(false);
    if let Some(structured) = &result.structured_content {
        if let Ok(text) = serde_json::to_string(structured) {
            return (text, is_error);
        }
    }
    let mut parts = Vec::new();
    for block in &result.content {
        if let Some(text) = block.as_text() {
            parts.push(text.text.clone());
        }
    }
    (parts.join("\n"), is_error)
}

pub async fn call_tool(
    client: &Peer<RoleClient>,
    name: &str,
    args: serde_json::Value,
    timeout: Duration,
) -> Result<(String, bool), String> {
    let arguments = match args {
        serde_json::Value::Object(map) => map,
        serde_json::Value::Null => serde_json::Map::new(),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("input".to_string(), other);
            map
        }
    };
    let params = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);
    let result = tokio::time::timeout(timeout, client.call_tool(params))
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    Ok(render_tool_result(&result))
}

pub fn allowed(tool: &str, allow: &Option<Vec<String>>) -> bool {
    match allow {
        None => true,
        Some(list) => list.iter().any(|pattern| tool_name_matches(pattern, tool)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_content_is_json_text() {
        let result = rmcp::model::CallToolResult::structured(serde_json::json!({"n": 1}));
        let (text, is_error) = render_tool_result(&result);
        assert!(!is_error);
        assert_eq!(text, r#"{"n":1}"#);
    }

    #[test]
    fn annotations_default_unsafe() {
        let hints = map_annotations(None);
        assert!(!hints.read_only);
        assert!(hints.destructive);
        assert!(!hints.idempotent);
        assert!(hints.open_world);
    }

    #[test]
    fn allowlist_filters_tools() {
        let allow = Some(vec!["status".to_string(), "log*".to_string()]);
        assert!(allowed("status", &allow));
        assert!(allowed("log_show", &allow));
        assert!(!allowed("push", &allow));
        assert!(allowed("push", &None));
    }
}
