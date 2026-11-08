//! Adapter integration tests against a wiremock HTTP server — no live API
//! (phase-01 plan: "no live API in CI").

use serde_json::json;
use the_loop_llm::LlmProvider;
use the_loop_llm::adapters::{CommandCodeProvider, OpenAiCompatibleProvider};
use the_loop_llm::request::{ModelRequest, ToolSpecWire};
use the_loop_types::StopReason;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn commandcode_lists_models() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("Authorization", "Bearer test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                { "id": "gpt-5.5", "object": "model", "created": 1794167066,
                  "owned_by": "command-code", "name": "GPT 5.5",
                  "context_length": 400000,
                  "supported_endpoints": ["/chat/completions", "/responses"] },
                { "id": "claude-sonnet-5", "object": "model", "created": 1794167066,
                  "owned_by": "command-code", "name": "Claude Sonnet 5",
                  "context_length": 1000000,
                  "supported_endpoints": ["/messages"] }
            ]
        })))
        .mount(&server)
        .await;

    let provider =
        CommandCodeProvider::new_test(reqwest::Client::new(), server.uri(), "test-token");
    let models = provider.list_models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gpt-5.5");
    assert_eq!(models[0].context_length, Some(400000));
    assert!(
        models[0]
            .capabilities
            .contains(&"/chat/completions".to_string())
    );
    assert_eq!(models[1].id, "claude-sonnet-5");
}

#[tokio::test]
async fn commandcode_chat_bearer_auth_and_parse() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("Authorization", "Bearer test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "model": "gpt-5.5",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hello from gateway" },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 3,
                "prompt_tokens_details": { "cached_tokens": 9 },
                "completion_tokens_details": { "reasoning_tokens": 1 }
            }
        })))
        .mount(&server)
        .await;

    let provider =
        CommandCodeProvider::new_test(reqwest::Client::new(), server.uri(), "test-token");
    let req = ModelRequest::new("gpt-5.5", "sys")
        .with_messages(vec![the_loop_types::Message::user("hi")]);
    let resp = provider.complete(req, None).await.unwrap();
    assert_eq!(resp.message.text(), Some("hello from gateway"));
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert_eq!(resp.model, "gpt-5.5");
    assert_eq!(resp.usage.input_tokens, 12);
    assert_eq!(resp.usage.cached_input_tokens, 9);
    assert_eq!(resp.usage.reasoning_tokens, 1);
}

#[tokio::test]
async fn openai_compat_ollama_shape() {
    // Ollama-style base URL: http://host/v1 with /v1/models and
    // /v1/chat/completions.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [ { "id": "llama3.1:8b", "object": "model" } ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "llama3.1:8b",
            "choices": [{ "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
        })))
        .mount(&server)
        .await;

    let provider = OpenAiCompatibleProvider::new_test(
        reqwest::Client::new(),
        format!("{}/v1", server.uri()),
        "",
    );
    let models = provider.list_models().await.unwrap();
    assert_eq!(models[0].id, "llama3.1:8b");

    let resp = provider
        .complete(ModelRequest::new("llama3.1:8b", ""), None)
        .await
        .unwrap();
    assert_eq!(resp.message.text(), Some("ok"));
}

#[tokio::test]
async fn retry_after_honored_on_429() {
    let server = MockServer::start().await;
    // First response: 429 with Retry-After: 1; second: success.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_json(json!({"error": {"message": "rate limited"}}))
                .insert_header("Retry-After", "1"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m",
            "choices": [{ "message": { "role": "assistant", "content": "finally" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
        })))
        .mount(&server)
        .await;

    let provider = OpenAiCompatibleProvider::new_test(reqwest::Client::new(), server.uri(), "");
    let start = std::time::Instant::now();
    let resp = provider
        .complete(ModelRequest::new("m", ""), None)
        .await
        .unwrap();
    assert_eq!(resp.message.text(), Some("finally"));
    // Retry-After: 1 was honored — the call took at least ~1s.
    assert!(start.elapsed() >= std::time::Duration::from_millis(900));
}

#[tokio::test]
async fn auth_failure_is_terminal_classification() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({"error": {"message": "invalid api key"}})),
        )
        .mount(&server)
        .await;

    let provider =
        OpenAiCompatibleProvider::new_test(reqwest::Client::new(), server.uri(), "bad-key");
    let err = provider
        .complete(ModelRequest::new("m", ""), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, the_loop_llm::LlmErrorKind::Auth);
    assert!(err.message.contains("401"));
    assert!(!err.is_retryable());
}

#[test]
fn build_body_serializes_tools_deterministically() {
    use the_loop_llm::wire::chat_completions::build_body;
    let req = ModelRequest::new("m", "s").with_tools(vec![
        ToolSpecWire {
            name: "b_tool".into(),
            description: "second".into(),
            parameters: json!({ "type": "object" }),
        },
        ToolSpecWire {
            name: "a_tool".into(),
            description: "first".into(),
            parameters: json!({ "type": "object" }),
        },
    ]);
    let body = build_body(&req, "commandcode");
    let tools = body["tools"].as_array().unwrap();
    // Harness-given order is preserved (harness sorts; spec §6.1).
    assert_eq!(tools[0]["function"]["name"], "b_tool");
    assert_eq!(tools[1]["function"]["name"], "a_tool");
    assert_eq!(body["messages"][0]["role"], "system");
}
