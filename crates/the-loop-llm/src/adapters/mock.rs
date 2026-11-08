//! `MockLlmProvider`: scripted responses for tests — no HTTP, no secrets.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::error::LlmError;
use crate::models::ModelInfo;
use crate::provider::{DeltaSink, TurnResult};
use crate::request::ModelRequest;
use the_loop_types::{ContentBlock, Message, ModelResponse, Role, StopReason, Usage};

type Scripted = dyn Fn(&ModelRequest) -> TurnResult + Send + Sync;

/// Returns canned responses in order; falls back to a final response when the
/// script is exhausted.
#[derive(Clone)]
pub struct MockLlmProvider {
    id: String,
    script: Arc<Mutex<VecDeque<TurnResult>>>,
    fallback: Arc<Scripted>,
}

impl std::fmt::Debug for MockLlmProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockLlmProvider")
            .field("id", &self.id)
            .finish()
    }
}

fn text_response(text: &str) -> TurnResult {
    Ok(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        },
        stop_reason: StopReason::EndTurn,
        usage: Usage {
            output_tokens: 1,
            ..Default::default()
        },
        model: "mock".to_string(),
    })
}

impl MockLlmProvider {
    pub fn new(id: &str) -> Self {
        Self::with_responses(id, vec![text_response("ok")])
    }

    /// Scripted responses, consumed one per call.
    pub fn with_responses(id: &str, responses: Vec<TurnResult>) -> Self {
        Self {
            id: id.to_string(),
            script: Arc::new(Mutex::new(responses.into())),
            fallback: Arc::new(|_| text_response("fallback")),
        }
    }

    pub fn push(&self, response: TurnResult) {
        self.script.lock().unwrap().push_back(response);
    }
}

#[async_trait]
impl crate::provider::LlmProvider for MockLlmProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(&self, req: ModelRequest, _on_delta: Option<&DeltaSink>) -> TurnResult {
        let next = self.script.lock().unwrap().pop_front();
        match next {
            Some(resp) => resp,
            None => (self.fallback)(&req),
        }
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        Ok(vec![ModelInfo {
            id: "mock".into(),
            name: Some("Mock model".into()),
            context_length: Some(4096),
            capabilities: vec![],
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::LlmProvider;

    #[tokio::test]
    async fn scripted_responses_are_consumed_in_order() {
        let mock = MockLlmProvider::with_responses(
            "mock",
            vec![
                Ok(ModelResponse {
                    message: Message::user("first"),
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                    model: "mock".into(),
                }),
                Err(LlmError::rate_limited("slow down", Some(2))),
            ],
        );
        let r1 = mock.complete(ModelRequest::new("m", "s"), None).await;
        assert_eq!(r1.unwrap().message.text().unwrap(), "first");
        let r2 = mock.complete(ModelRequest::new("m", "s"), None).await;
        assert_eq!(
            r2.unwrap_err().kind,
            crate::error::LlmErrorKind::RateLimited
        );
        // Exhausted → fallback
        let r3 = mock.complete(ModelRequest::new("m", "s"), None).await;
        assert_eq!(r3.unwrap().message.text().unwrap(), "fallback");
    }
}
