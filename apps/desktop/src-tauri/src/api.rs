//! Client for `https://workload-api.local.dev`.
//!
//! Bearer auth on every route except `GET /health`.
//! Create body: goal, agent, mode (`direct`, `orchestrated`, or `parallel`), workspace_id, model_alias, budget.
//! Follow-up body: goal, agent, mode, model_alias, budget.
//! Approval body: allow, reason, remember. The API sets `by` from the token.
//! Snapshot upload is a raw `application/x-tar` body.

use std::time::Duration;

use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::snapshot::MAX_SNAPSHOT_BYTES;

pub const API_BASE: &str = "https://workload-api.local.dev";

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("paste the bootstrap token in settings")]
    NoToken,
    #[error("{status}: {message}")]
    Http { status: u16, message: String },
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Other(String),
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub title: String,
    pub agent: String,
    pub mode: String,
    pub status: String,
    pub turn: u32,
    pub cost_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<ApprovalView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetBody>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub awakeable_id: String,
    pub action: String,
    pub risk: String,
    pub details: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentChoice {
    pub name: String,
    pub description: String,
}

/// Per-task caps for a session. Cumulative over the session; a budget can only
/// lower the harness limits, and an exhausted run settles `incomplete`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BudgetBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
}

impl BudgetBody {
    pub fn is_empty(&self) -> bool {
        self.max_turns.is_none()
            && self.max_total_tokens.is_none()
            && self.max_cost_usd.is_none()
            && self.max_duration_secs.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_turns == Some(0) {
            return Err("budget turns must be above zero".into());
        }
        if self.max_total_tokens == Some(0) {
            return Err("budget tokens must be above zero".into());
        }
        if let Some(cost) = self.max_cost_usd {
            if !cost.is_finite() || cost <= 0.0 {
                return Err("budget cost must be above zero".into());
            }
        }
        if self.max_duration_secs == Some(0) {
            return Err("budget seconds must be above zero".into());
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub struct GoalBody<'a> {
    pub goal: &'a str,
    pub agent: &'a str,
    pub mode: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_alias: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetBody>,
}

#[derive(Serialize)]
struct ApprovalBody<'a> {
    allow: bool,
    reason: &'a str,
    remember: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: String,
}

pub struct Api {
    http: reqwest::Client,
    base: String,
}

impl Api {
    pub fn with_client(http: reqwest::Client, base: impl Into<String>) -> Self {
        Self {
            http,
            base: base.into().trim_end_matches('/').to_string(),
        }
    }

    #[cfg(test)]
    pub fn new(base: impl Into<String>) -> Self {
        let http = reqwest::Client::builder().build().expect("http client");
        Self::with_client(http, base)
    }

    pub async fn health(&self) -> Result<(), ApiError> {
        let resp = self
            .http
            .get(format!("{}/health", self.base))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(net)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(error_from(resp).await)
        }
    }

    pub async fn create_workspace(&self, token: &str, name: &str) -> Result<String, ApiError> {
        let resp = self
            .bearer(
                token,
                self.http.post(format!("{}/v1/workspaces", self.base)),
            )?
            .timeout(Duration::from_secs(30))
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        let value: Value = resp.json().await.map_err(net)?;
        parse_workspace_id(&value)
    }

    pub async fn put_snapshot(
        &self,
        token: &str,
        id: &str,
        bytes: Vec<u8>,
    ) -> Result<(), ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http
                    .put(format!("{}/v1/workspaces/{id}/snapshot", self.base)),
            )?
            .timeout(Duration::from_secs(120))
            .header("content-type", "application/x-tar")
            .body(bytes)
            .send()
            .await
            .map_err(net)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(error_from(resp).await)
        }
    }

    pub async fn get_snapshot(&self, token: &str, id: &str) -> Result<Vec<u8>, ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http
                    .get(format!("{}/v1/workspaces/{id}/snapshot", self.base)),
            )?
            .timeout(Duration::from_secs(120))
            .header("accept", "application/x-tar")
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        let bytes = resp.bytes().await.map_err(net)?;
        if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
            return Err(ApiError::Other("snapshot is over 100MB".into()));
        }
        Ok(bytes.to_vec())
    }

    pub async fn create_session(
        &self,
        token: &str,
        body: &GoalBody<'_>,
    ) -> Result<SessionView, ApiError> {
        let resp = self
            .bearer(token, self.http.post(format!("{}/v1/sessions", self.base)))?
            .timeout(Duration::from_secs(60))
            .json(body)
            .send()
            .await
            .map_err(net)?;
        read_session(resp, None).await
    }

    pub async fn post_message(
        &self,
        token: &str,
        id: &str,
        body: &GoalBody<'_>,
    ) -> Result<SessionView, ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http
                    .post(format!("{}/v1/sessions/{id}/messages", self.base)),
            )?
            .timeout(Duration::from_secs(60))
            .json(body)
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        if resp.status().as_u16() == 204 {
            return self.get_session(token, id).await;
        }
        let text = resp.text().await.map_err(net)?;
        if text.trim().is_empty() {
            return self.get_session(token, id).await;
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|err| ApiError::Other(format!("session response: {err}")))?;
        if as_string(&value, "id").is_some() || as_string(&value, "session_id").is_some() {
            let mut view = parse_session(&value)?;
            if view.id.is_empty() {
                view.id = id.to_string();
            }
            return Ok(view);
        }
        self.get_session(token, id).await
    }

    pub async fn list_sessions(&self, token: &str) -> Result<Vec<SessionView>, ApiError> {
        let resp = self
            .bearer(token, self.http.get(format!("{}/v1/sessions", self.base)))?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        let value: Value = resp.json().await.map_err(net)?;
        parse_session_list(&value)
    }

    pub async fn get_session(&self, token: &str, id: &str) -> Result<SessionView, ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http.get(format!("{}/v1/sessions/{id}", self.base)),
            )?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        let value: Value = resp.json().await.map_err(net)?;
        let mut view = parse_session(&value)?;
        if view.id.is_empty() {
            view.id = id.to_string();
        }
        Ok(view)
    }

    pub async fn approve(
        &self,
        token: &str,
        id: &str,
        allow: bool,
        reason: &str,
        remember: bool,
    ) -> Result<(), ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http
                    .post(format!("{}/v1/sessions/{id}/approvals", self.base)),
            )?
            .timeout(Duration::from_secs(30))
            .json(&ApprovalBody {
                allow,
                reason,
                remember,
            })
            .send()
            .await
            .map_err(net)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(error_from(resp).await)
        }
    }

    pub async fn cancel(&self, token: &str, id: &str) -> Result<(), ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http
                    .post(format!("{}/v1/sessions/{id}/cancel", self.base)),
            )?
            .timeout(Duration::from_secs(30))
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(net)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(error_from(resp).await)
        }
    }

    pub async fn models(&self, token: &str) -> Result<Vec<ModelChoice>, ApiError> {
        self.list(token, "/v1/models", "models", parse_models).await
    }

    pub async fn agents(&self, token: &str) -> Result<Vec<AgentChoice>, ApiError> {
        self.list(token, "/v1/agents", "agents", parse_agents).await
    }

    pub async fn open_events(
        &self,
        token: &str,
        id: &str,
        since: u64,
    ) -> Result<reqwest::Response, ApiError> {
        let id = path_id(id)?;
        let resp = self
            .bearer(
                token,
                self.http.get(format!(
                    "{}/v1/sessions/{id}/events?since={since}",
                    self.base
                )),
            )?
            .timeout(Duration::from_secs(30 * 60))
            .header("accept", "text/event-stream")
            .header("last-event-id", since.to_string())
            .send()
            .await
            .map_err(net)?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(error_from(resp).await)
        }
    }

    async fn list<T>(
        &self,
        token: &str,
        path: &str,
        _key: &str,
        parse: fn(&Value) -> Result<Vec<T>, ApiError>,
    ) -> Result<Vec<T>, ApiError> {
        let resp = self
            .bearer(token, self.http.get(format!("{}{path}", self.base)))?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(net)?;
        if !resp.status().is_success() {
            return Err(error_from(resp).await);
        }
        let value: Value = resp.json().await.map_err(net)?;
        parse(&value)
    }

    fn bearer(&self, token: &str, req: RequestBuilder) -> Result<RequestBuilder, ApiError> {
        let token = token.trim();
        if token.is_empty() {
            return Err(ApiError::NoToken);
        }
        Ok(req.bearer_auth(token))
    }
}

pub fn normalize_status(raw: &str) -> String {
    let flat: String = raw
        .trim()
        .chars()
        .filter(|c| *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect();
    match flat.as_str() {
        "" => "idle".into(),
        "awaitingapproval" => "awaiting_approval".into(),
        other => other.to_string(),
    }
}

pub fn is_terminal(status: &str) -> bool {
    matches!(
        normalize_status(status).as_str(),
        "done" | "incomplete" | "failed" | "cancelled"
    )
}

pub fn event_name(event: &Value) -> String {
    event
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn drain_frames(buf: &mut String) -> Vec<SseFrame> {
    let mut frames = Vec::new();
    while let Some((at, len)) = find_sep(buf) {
        let raw = buf[..at].to_string();
        buf.drain(..at + len);
        if let Some(frame) = parse_frame(&raw) {
            frames.push(frame);
        }
    }
    frames
}

pub fn event_from_frame(frame: &SseFrame, fallback_seq: u64) -> Option<(u64, Value)> {
    if matches!(frame.event.as_deref(), Some("ping" | "heartbeat")) {
        return None;
    }
    if frame.data.trim().is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(frame.data.trim()).ok()?;
    let (seq_from_body, event) = unwrap_event(value);
    let seq = frame
        .id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())
        .or(seq_from_body)
        .unwrap_or(fallback_seq);
    Some((seq, event))
}

fn find_sep(buf: &str) -> Option<(usize, usize)> {
    let candidates = [
        buf.find("\r\n\r\n").map(|at| (at, 4)),
        buf.find("\n\n").map(|at| (at, 2)),
        buf.find("\r\r").map(|at| (at, 2)),
    ];
    candidates.into_iter().flatten().min_by_key(|(at, _)| *at)
}

fn parse_frame(raw: &str) -> Option<SseFrame> {
    let mut id = None;
    let mut event = None;
    let mut data = Vec::new();
    for line in raw.split(['\n', '\r']) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("id:") {
            id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    if data.is_empty() && id.is_none() {
        return None;
    }
    Some(SseFrame {
        id,
        event,
        data: data.join("\n"),
    })
}

fn unwrap_event(value: Value) -> (Option<u64>, Value) {
    let seq = value.get("seq").and_then(|item| item.as_u64());
    if let Some(event) = value.get("event").cloned().filter(|item| item.is_object()) {
        return (seq, event);
    }
    if let Some(payload) = value.get("payload") {
        if payload.is_object() {
            return (seq, payload.clone());
        }
        if let Some(text) = payload.as_str() {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return (seq, parsed);
            }
        }
    }
    (seq, value)
}

async fn read_session(
    resp: reqwest::Response,
    fallback_id: Option<&str>,
) -> Result<SessionView, ApiError> {
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    let text = resp.text().await.map_err(net)?;
    if text.trim().is_empty() {
        return Err(ApiError::Other("empty session response".into()));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|err| ApiError::Other(format!("session response: {err}")))?;
    let mut view = parse_session(&value)?;
    if view.id.is_empty() {
        if let Some(id) = fallback_id {
            view.id = id.to_string();
        }
    }
    if view.id.is_empty() {
        return Err(ApiError::Other("session response had no id".into()));
    }
    let _ = fallback_id;
    Ok(view)
}

fn parse_session_list(value: &Value) -> Result<Vec<SessionView>, ApiError> {
    let Some(items) = list_array(value, "sessions") else {
        return Err(ApiError::Other("sessions response was not a list".into()));
    };
    let mut out = Vec::new();
    for item in items {
        if as_string(item, "id").is_none() && as_string(item, "session_id").is_none() {
            continue;
        }
        out.push(parse_session(item)?);
    }
    Ok(out)
}

fn parse_session(value: &Value) -> Result<SessionView, ApiError> {
    let id = as_string(value, "id")
        .or_else(|| as_string(value, "session_id"))
        .unwrap_or_default();
    if id.is_empty() {
        return Err(ApiError::Other("session response had no id".into()));
    }
    let pending = value
        .get("pending_approval")
        .filter(|item| item.is_object())
        .map(parse_approval);
    Ok(SessionView {
        id,
        workspace_id: as_string(value, "workspace_id"),
        title: as_string(value, "title").unwrap_or_default(),
        agent: as_string(value, "agent").unwrap_or_else(|| "main".into()),
        mode: as_string(value, "mode")
            .map(|mode| mode.to_ascii_lowercase())
            .filter(|mode| !mode.is_empty())
            .unwrap_or_else(|| "direct".into()),
        status: normalize_status(&as_string(value, "status").unwrap_or_default()),
        turn: as_u64(value, "turn") as u32,
        cost_usd: as_f64(value, "cost_usd"),
        error: as_string(value, "error").filter(|text| !text.is_empty()),
        final_answer: as_string(value, "final_answer").filter(|text| !text.is_empty()),
        pending_approval: pending,
        invocation_id: as_string(value, "invocation_id"),
        updated_at: as_string(value, "updated_at").or_else(|| as_string(value, "created_at")),
        budget: parse_budget(value.get("budget")),
    })
}

fn parse_budget(value: Option<&Value>) -> Option<BudgetBody> {
    let value = value.filter(|item| item.is_object())?;
    let budget = BudgetBody {
        max_turns: value
            .get("max_turns")
            .and_then(|item| item.as_u64())
            .map(|turns| turns.min(u32::MAX as u64) as u32),
        max_total_tokens: value.get("max_total_tokens").and_then(|item| item.as_u64()),
        max_cost_usd: value.get("max_cost_usd").and_then(|item| item.as_f64()),
        max_duration_secs: value
            .get("max_duration_secs")
            .and_then(|item| item.as_u64()),
    };
    if budget.is_empty() {
        None
    } else {
        Some(budget)
    }
}

fn parse_approval(value: &Value) -> ApprovalView {
    ApprovalView {
        awakeable_id: as_string(value, "awakeable_id").unwrap_or_default(),
        action: as_string(value, "action").unwrap_or_else(|| "approval".into()),
        risk: as_string(value, "risk")
            .unwrap_or_default()
            .to_ascii_lowercase(),
        details: as_string(value, "details").unwrap_or_default(),
    }
}

fn parse_workspace_id(value: &Value) -> Result<String, ApiError> {
    as_string(value, "id")
        .or_else(|| as_string(value, "workspace_id"))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::Other("workspace response had no id".into()))
}

fn parse_models(value: &Value) -> Result<Vec<ModelChoice>, ApiError> {
    let Some(items) = list_array(value, "models") else {
        return Err(ApiError::Other("models response was not a list".into()));
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let id = as_string(item, "id").filter(|id| !id.is_empty())?;
            Some(ModelChoice {
                id,
                name: as_string(item, "name").filter(|name| !name.is_empty()),
                context_length: item.get("context_length").and_then(|n| n.as_u64()),
            })
        })
        .collect())
}

fn parse_agents(value: &Value) -> Result<Vec<AgentChoice>, ApiError> {
    let Some(items) = list_array(value, "agents") else {
        return Err(ApiError::Other("agents response was not a list".into()));
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let name = as_string(item, "name")
                .or_else(|| as_string(item, "id"))
                .filter(|name| !name.is_empty())?;
            Some(AgentChoice {
                name,
                description: as_string(item, "description").unwrap_or_default(),
            })
        })
        .collect())
}

fn list_array<'a>(value: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    value
        .as_array()
        .or_else(|| value.get(key).and_then(|item| item.as_array()))
}

fn as_string(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn as_u64(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(|item| item.as_u64()).unwrap_or(0)
}

fn as_f64(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(|item| item.as_f64()).unwrap_or(0.0)
}

fn path_id(id: &str) -> Result<&str, ApiError> {
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(id)
    } else {
        Err(ApiError::Other("invalid id".into()))
    }
}

fn net(err: reqwest::Error) -> ApiError {
    ApiError::Network(err.to_string())
}

async fn error_from(resp: reqwest::Response) -> ApiError {
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|item| item.as_str())
                .map(str::to_string)
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "request failed".into()
            } else {
                trimmed.chars().take(300).collect()
            }
        });
    ApiError::Http { status, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_base_is_the_service_hostname() {
        assert_eq!(API_BASE, "https://workload-api.local.dev");
        let host = API_BASE.trim_start_matches("https://");
        assert_eq!(host, "workload-api.local.dev");
        assert!(!host.contains(':'));
        assert!(!host.contains("localhost"));
    }

    #[test]
    fn goal_body_matches_the_plan() {
        let body = GoalBody {
            goal: "fix the parser",
            agent: "explore",
            mode: "orchestrated",
            workspace_id: Some("ws1"),
            model_alias: Some("fast"),
            budget: None,
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["goal"], "fix the parser");
        assert_eq!(value["agent"], "explore");
        assert_eq!(value["mode"], "orchestrated");
        assert_eq!(value["workspace_id"], "ws1");
        assert_eq!(value["model_alias"], "fast");
        assert!(value.get("budget").is_none());
        assert!(value.get("max_turns").is_none());
        assert!(value.get("by").is_none());

        let follow = GoalBody {
            goal: "continue",
            agent: "main",
            mode: "direct",
            workspace_id: None,
            model_alias: None,
            budget: None,
        };
        let value = serde_json::to_value(&follow).unwrap();
        assert!(value.get("workspace_id").is_none());
        assert!(value.get("model_alias").is_none());
        assert!(value.get("budget").is_none());

        let budgeted = GoalBody {
            goal: "continue",
            agent: "main",
            mode: "direct",
            workspace_id: None,
            model_alias: None,
            budget: Some(BudgetBody {
                max_turns: Some(3),
                max_cost_usd: Some(1.5),
                ..Default::default()
            }),
        };
        let value = serde_json::to_value(&budgeted).unwrap();
        assert_eq!(
            value["budget"],
            serde_json::json!({"max_turns": 3, "max_cost_usd": 1.5})
        );
    }

    #[test]
    fn budget_body_rejects_zero_and_keeps_set_keys() {
        let empty = BudgetBody::default();
        assert!(empty.is_empty());
        assert!(empty.validate().is_ok());
        assert!(BudgetBody {
            max_turns: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_total_tokens: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_duration_secs: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_cost_usd: Some(0.0),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_cost_usd: Some(-1.5),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_cost_usd: Some(f64::NAN),
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(BudgetBody {
            max_turns: Some(3),
            max_total_tokens: Some(150_000),
            max_cost_usd: Some(1.5),
            max_duration_secs: Some(1800),
        }
        .validate()
        .is_ok());

        let value = serde_json::to_value(BudgetBody {
            max_turns: Some(3),
            max_cost_usd: Some(1.5),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"max_turns": 3, "max_cost_usd": 1.5})
        );
    }

    #[test]
    fn parses_a_session_budget_only_when_present() {
        let session = parse_session(&serde_json::json!({
            "id": "s3",
            "budget": {
                "max_turns": 3,
                "max_total_tokens": 150000,
                "max_cost_usd": 1.5,
                "max_duration_secs": 1800
            }
        }))
        .unwrap();
        assert_eq!(
            session.budget,
            Some(BudgetBody {
                max_turns: Some(3),
                max_total_tokens: Some(150_000),
                max_cost_usd: Some(1.5),
                max_duration_secs: Some(1800),
            })
        );

        let plain = parse_session(&serde_json::json!({"id": "s4"})).unwrap();
        assert!(plain.budget.is_none());
        let hollow = parse_session(&serde_json::json!({"id": "s5", "budget": {}})).unwrap();
        assert!(hollow.budget.is_none());
    }

    #[test]
    fn approval_body_has_no_by_field() {
        let body = ApprovalBody {
            allow: false,
            reason: "run tests first",
            remember: true,
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["allow"], false);
        assert_eq!(value["reason"], "run tests first");
        assert_eq!(value["remember"], true);
        assert!(value.get("by").is_none());
    }

    #[test]
    fn parses_session_shapes() {
        let session = parse_session(&serde_json::json!({
            "session_id": "s1",
            "status": "awaitingapproval",
            "turn": 2,
            "cost_usd": 0.01,
            "workspace_id": "w1",
            "pending_approval": {
                "awakeable_id": "a1",
                "action": "shell",
                "risk": "High",
                "details": "rm"
            }
        }))
        .unwrap();
        assert_eq!(session.id, "s1");
        assert_eq!(session.status, "awaiting_approval");
        assert!(is_terminal("done"));
        assert!(!is_terminal(&session.status));
        let pending = session.pending_approval.unwrap();
        assert_eq!(pending.risk, "high");
        assert_eq!(pending.action, "shell");

        let list = parse_session_list(&serde_json::json!({
            "sessions": [
                {"id": "s2", "title": "fix", "status": "running", "agent": "main", "mode": "direct"}
            ]
        }))
        .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "fix");

        let models = parse_models(&serde_json::json!([
            {"id": "deepseek/deepseek-v4-pro", "name": null, "context_length": 1000, "capabilities": ["tools"]}
        ]))
        .unwrap();
        assert_eq!(models[0].id, "deepseek/deepseek-v4-pro");
        let agents = parse_agents(&serde_json::json!({
            "agents": [{"name": "explore", "description": "read"}]
        }))
        .unwrap();
        assert_eq!(agents[0].name, "explore");
        assert_eq!(agents[0].description, "read");
    }

    #[test]
    fn parses_sse_frames_and_wrapped_events() {
        let mut buf = "id: 3\ndata: {\"type\":\"turnstarted\",\"turn\":1}\n\n: ping\n\nid: 4\ndata: {\"seq\":9,\"event\":{\"type\":\"tool_started\",\"id\":\"t1\",\"name\":\"shell\"}}\n\n".to_string();
        let frames = drain_frames(&mut buf);
        assert_eq!(frames.len(), 2, "{buf:?}");
        let (seq, event) = event_from_frame(&frames[0], 1).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(event_name(&event), "turnstarted");
        let (seq, event) = event_from_frame(&frames[1], 1).unwrap();
        assert_eq!(seq, 4);
        assert_eq!(event["name"], "shell");
        assert!(buf.trim().is_empty());
    }

    #[tokio::test]
    async fn requests_use_the_plan_routes_and_bearer_token() {
        let (base, capture) = serve(
            201,
            r#"{"id":"sess1","status":"pending","agent":"explore","mode":"orchestrated","workspace_id":"ws1","title":"fix the parser"}"#,
        )
        .await;
        let api = Api::new(base);
        let view = api
            .create_session(
                "test-token",
                &GoalBody {
                    goal: "fix the parser",
                    agent: "explore",
                    mode: "orchestrated",
                    workspace_id: Some("ws1"),
                    model_alias: Some("fast"),
                    budget: None,
                },
            )
            .await
            .unwrap();
        let raw = capture.await.unwrap();
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("post /v1/sessions "));
        assert!(lower.contains("authorization: bearer test-token"));
        assert!(raw.contains("\"goal\":\"fix the parser\""));
        assert!(raw.contains("\"mode\":\"orchestrated\""));
        assert!(raw.contains("\"model_alias\":\"fast\""));
        assert!(!raw.contains("\"by\""));
        assert_eq!(view.id, "sess1");
        assert_eq!(view.mode, "orchestrated");

        let (base, capture) = serve(200, r#"{}"#).await;
        Api::new(base)
            .approve("test-token", "sess1", false, "run tests first", true)
            .await
            .unwrap();
        let raw = capture.await.unwrap();
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("post /v1/sessions/sess1/approvals "));
        assert!(raw.contains("\"allow\":false"));
        assert!(raw.contains("\"remember\":true"));
        assert!(!raw.contains("\"by\""));

        let (base, capture) = serve(200, "ok").await;
        Api::new(base).health().await.unwrap();
        let raw = capture.await.unwrap().to_ascii_lowercase();
        assert!(raw.contains("get /health "));
        assert!(!raw.contains("authorization"));

        let (base, capture) = serve(200, "tar-bytes").await;
        Api::new(base)
            .put_snapshot("test-token", "ws1", b"tar-bytes".to_vec())
            .await
            .unwrap();
        let raw = capture.await.unwrap();
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("put /v1/workspaces/ws1/snapshot "));
        assert!(lower.contains("content-type: application/x-tar"));
        assert!(lower.contains("authorization: bearer test-token"));
        assert!(raw.contains("tar-bytes"));
    }

    async fn serve(
        code: u16,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_req(&mut sock).await;
            let _ = tx.send(req);
            let reason = if code == 200 {
                "OK"
            } else if code == 201 {
                "Created"
            } else {
                "Error"
            };
            let resp = format!(
                "HTTP/1.1 {code} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            use tokio::io::AsyncWriteExt;
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        (format!("http://{addr}"), rx)
    }

    async fn read_req(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = match sock.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            buf.extend_from_slice(&tmp[..n]);
            if let Some(end) = find_sub(&buf, b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&buf[..end]);
                let len = header.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    if key.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                });
                if buf.len() >= end + 4 + len.unwrap_or(0) {
                    break;
                }
            }
            if buf.len() > 2_000_000 {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len())
            .position(|window| window == needle)
    }
}
