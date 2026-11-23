//! Record and replay model turns. The key is the sha256 of the canonical
//! request with `cache_key` left out, so a prompt change misses instead of
//! replaying the wrong turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use the_loop_types::Message;

use crate::error::{LlmError, LlmErrorKind};
use crate::provider::{DeltaSink, LlmProvider, TurnResult};
use crate::request::{ModelRequest, ReasoningEffort, ResponseFormat, ToolChoice, ToolSpecWire};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CassetteMode {
    Record,
    Replay,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CassetteLine {
    key: String,
    request: serde_json::Value,
    response: the_loop_types::ModelResponse,
}

#[derive(Serialize)]
struct Canonical<'a> {
    model: &'a str,
    system: &'a str,
    messages: &'a [Message],
    tools: &'a [ToolSpecWire],
    tool_choice: ToolChoice,
    parallel_tool_calls: Option<bool>,
    max_output_tokens: u32,
    response_format: &'a Option<ResponseFormat>,
    reasoning_effort: Option<ReasoningEffort>,
}

fn canonical_request(req: &ModelRequest) -> Result<(String, serde_json::Value), LlmError> {
    let value = serde_json::to_value(Canonical {
        model: &req.model,
        system: &req.system,
        messages: &req.messages,
        tools: &req.tools,
        tool_choice: req.tool_choice,
        parallel_tool_calls: req.parallel_tool_calls,
        max_output_tokens: req.max_output_tokens,
        response_format: &req.response_format,
        reasoning_effort: req.reasoning_effort,
    })
    .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?;
    let bytes = serde_json::to_vec(&value)
        .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?;
    let digest = Sha256::digest(&bytes);
    Ok((format!("{digest:x}"), value))
}

fn first_diff(left: &str, right: &str) -> String {
    let left_lines: Vec<&str> = left.lines().collect();
    let right_lines: Vec<&str> = right.lines().collect();
    let n = left_lines.len().max(right_lines.len());
    for i in 0..n {
        let l = left_lines.get(i).copied().unwrap_or("");
        let r = right_lines.get(i).copied().unwrap_or("");
        if l != r {
            return format!("line {}: cassette `{l}` request `{r}`", i + 1);
        }
    }
    "requests differ".into()
}

/// LLM calls keyed by the canonical request.
#[derive(Debug)]
pub struct CassetteProvider {
    mode: CassetteMode,
    path: PathBuf,
    inner: Option<Arc<dyn LlmProvider>>,
    entries: Mutex<BTreeMap<String, CassetteLine>>,
}

impl CassetteProvider {
    pub fn record(path: impl Into<PathBuf>, inner: Arc<dyn LlmProvider>) -> Result<Self, LlmError> {
        Self::open(CassetteMode::Record, path.into(), Some(inner))
    }

    pub fn replay(path: impl Into<PathBuf>) -> Result<Self, LlmError> {
        Self::open(CassetteMode::Replay, path.into(), None)
    }

    fn open(
        mode: CassetteMode,
        path: PathBuf,
        inner: Option<Arc<dyn LlmProvider>>,
    ) -> Result<Self, LlmError> {
        let entries = load_entries(&path)?;
        Ok(Self {
            mode,
            path,
            inner,
            entries: Mutex::new(entries),
        })
    }

    fn flush(&self) -> Result<(), LlmError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?;
            }
        }
        let entries = self
            .entries
            .lock()
            .map_err(|_| LlmError::new(LlmErrorKind::Other, "cassette lock poisoned"))?;
        let mut body = String::new();
        for line in entries.values() {
            body.push_str(
                &serde_json::to_string(line)
                    .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?,
            );
            body.push('\n');
        }
        std::fs::write(&self.path, body)
            .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))
    }
}

fn load_entries(path: &Path) -> Result<BTreeMap<String, CassetteLine>, LlmError> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| LlmError::new(LlmErrorKind::Config, e.to_string()))?;
    let mut entries = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: CassetteLine = serde_json::from_str(line).map_err(|e| {
            LlmError::new(
                LlmErrorKind::Config,
                format!("{} line {}: {e}", path.display(), n + 1),
            )
        })?;
        entries.insert(parsed.key.clone(), parsed);
    }
    Ok(entries)
}

#[async_trait]
impl LlmProvider for CassetteProvider {
    fn id(&self) -> &str {
        "cassette"
    }

    async fn complete(&self, req: ModelRequest, on_delta: Option<&DeltaSink>) -> TurnResult {
        let (key, request) = canonical_request(&req)?;
        match self.mode {
            CassetteMode::Replay => {
                let entries = self
                    .entries
                    .lock()
                    .map_err(|_| LlmError::new(LlmErrorKind::Other, "cassette lock poisoned"))?;
                if let Some(hit) = entries.get(&key) {
                    return Ok(hit.response.clone());
                }
                let pretty = serde_json::to_string_pretty(&request).unwrap_or_default();
                let sample = entries
                    .values()
                    .next()
                    .map(|line| serde_json::to_string_pretty(&line.request).unwrap_or_default())
                    .unwrap_or_default();
                Err(LlmError::new(
                    LlmErrorKind::BadRequest,
                    format!("cassette miss for {key}: {}", first_diff(&sample, &pretty)),
                ))
            }
            CassetteMode::Record => {
                let inner = self.inner.as_ref().ok_or_else(|| {
                    LlmError::new(LlmErrorKind::Config, "record mode needs a provider")
                })?;
                let response = inner.complete(req, on_delta).await?;
                {
                    let mut entries = self.entries.lock().map_err(|_| {
                        LlmError::new(LlmErrorKind::Other, "cassette lock poisoned")
                    })?;
                    entries.insert(
                        key.clone(),
                        CassetteLine {
                            key,
                            request,
                            response: response.clone(),
                        },
                    );
                }
                self.flush()?;
                Ok(response)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::mock::MockLlmProvider;

    fn request(system: &str) -> ModelRequest {
        ModelRequest::new("mock", system)
    }

    #[tokio::test]
    async fn cassette_replay_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        let inner = Arc::new(MockLlmProvider::with_responses(
            "mock",
            vec![Ok(the_loop_types::ModelResponse {
                message: the_loop_types::Message::assistant(vec![
                    the_loop_types::ContentBlock::text("same"),
                ]),
                stop_reason: the_loop_types::StopReason::EndTurn,
                usage: the_loop_types::Usage::default(),
                model: "mock".into(),
            })],
        ));
        let recording = CassetteProvider::record(&path, inner).unwrap();
        let once = recording.complete(request("hello"), None).await.unwrap();
        let replay = CassetteProvider::replay(&path).unwrap();
        let a = replay.complete(request("hello"), None).await.unwrap();
        let b = replay.complete(request("hello"), None).await.unwrap();
        assert_eq!(once, a);
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn cassette_miss_shows_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        let inner = Arc::new(MockLlmProvider::new("mock"));
        CassetteProvider::record(&path, inner)
            .unwrap()
            .complete(request("hello"), None)
            .await
            .unwrap();
        let err = CassetteProvider::replay(&path)
            .unwrap()
            .complete(request("hello!"), None)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("cassette miss"), "{text}");
        assert!(text.contains("hello"), "{text}");
        assert!(text.contains("hello!"), "{text}");
    }
}
