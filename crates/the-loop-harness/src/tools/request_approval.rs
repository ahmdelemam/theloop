//! `request_approval` — the model asks before a risky action. The permission
//! policy treats it as destructive, so the runtime waits for a person before
//! this body runs.

use async_trait::async_trait;
use the_loop_types::RiskLevel;

use crate::tools::spec::{
    Tool, ToolAnnotations, ToolContext, ToolError, ToolKind, ToolOutput, ToolSpec, schema_object,
};

/// What the approver should see for a `request_approval` call.
pub fn approval_view(input: &serde_json::Value) -> (String, RiskLevel, String) {
    let action = input["action"].as_str().unwrap_or("").trim().to_string();
    let risk = match input["risk_level"].as_str() {
        Some("high") => RiskLevel::High,
        Some("low") => RiskLevel::Low,
        _ => RiskLevel::Medium,
    };
    let details = input["details"].as_str().unwrap_or("").trim().to_string();
    (action, risk, details)
}

pub struct RequestApprovalTool {
    spec: ToolSpec,
}

impl RequestApprovalTool {
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "request_approval".to_string(),
                description: "Ask a person before a destructive or high-risk action. Blocks until they approve or reject.".to_string(),
                input_schema: schema_object(
                    serde_json::json!({
                        "action": {"type": "string"},
                        "risk_level": {"type": "string", "enum": ["low", "medium", "high"]},
                        "details": {"type": "string"}
                    }),
                    &["action", "risk_level"],
                ),
                annotations: ToolAnnotations {
                    read_only: false,
                    destructive: true,
                    idempotent: false,
                    open_world: false,
                },
                kind: ToolKind::Durable,
                timeout: std::time::Duration::from_secs(86_400),
                max_output_tokens: 1_000,
            },
        }
    }
}

impl Default for RequestApprovalTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for RequestApprovalTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if action.is_empty() {
            return Err(ToolError::Recoverable("action is required".into()));
        }
        Ok(ToolOutput::new(format!("approved: {action}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_view_uses_the_model_action() {
        let (action, risk, details) = approval_view(&serde_json::json!({
            "action": "drop the production table",
            "risk_level": "high",
            "details": "irreversible"
        }));
        assert_eq!(action, "drop the production table");
        assert_eq!(risk, RiskLevel::High);
        assert_eq!(details, "irreversible");
    }
}
