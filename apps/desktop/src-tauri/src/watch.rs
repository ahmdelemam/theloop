use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};

use crate::api::{self, is_terminal, ApiError};
use crate::snapshot;
use crate::state::{self, lock, Review};

pub fn stop(app: &AppHandle) {
    let app_state = app.state::<state::AppState>();
    app_state.watch_gen.fetch_add(1, Ordering::SeqCst);
    let handle = lock(&app_state.watch).take();
    if let Some(handle) = handle {
        handle.abort();
    }
}

pub fn start(app: AppHandle, session_id: String) {
    let gen = {
        let app_state = app.state::<state::AppState>();
        let gen = app_state.watch_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = lock(&app_state.watch).take();
        if let Some(handle) = handle {
            handle.abort();
        }
        gen
    };
    let app_for_task = app.clone();
    let session_for_task = session_id.clone();
    let handle = tauri::async_runtime::spawn(async move {
        if let Err(err) = run(&app_for_task, &session_for_task, gen).await {
            if alive(&app_for_task, gen) {
                emit_error(&app_for_task, &session_for_task, err);
            }
        }
    });
    *lock(&app.state::<state::AppState>().watch) = Some(handle);
}

async fn run(app: &AppHandle, session_id: &str, gen: u64) -> Result<(), String> {
    if !alive(app, gen) {
        return Ok(());
    }
    let messages = lock(&app.state::<state::AppState>().local).messages(session_id);
    let _ = app.emit(
        "watch-reset",
        json!({ "session_id": session_id, "messages": messages }),
    );

    let token = match tauri::async_runtime::spawn_blocking(crate::keychain::get_token)
        .await
        .map_err(|err| err.to_string())?
    {
        Ok(Some(token)) => token,
        Ok(None) => {
            emit_error(app, session_id, "paste the bootstrap token in settings");
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    let api = api_for(app);
    let status = api
        .get_session(&token, session_id)
        .await
        .map_err(|err| err.to_string())?;
    remember_workspace(app, &status);
    let _ = app.emit("session-status", &status);
    if is_terminal(&status.status) {
        pull_review(app, &token, session_id).await?;
        let _ = app.emit("sessions-changed", json!({ "session_id": session_id }));
        return Ok(());
    }

    let mut since = 0u64;
    let mut failures = 0u32;
    loop {
        if !alive(app, gen) {
            return Ok(());
        }
        match read_events(app, &api, &token, session_id, since, gen).await {
            Ok(last) => {
                since = last;
                failures = 0;
            }
            Err(err) => {
                if !alive(app, gen) {
                    return Ok(());
                }
                let status_code = err.status();
                emit_error(app, session_id, err.to_string());
                if matches!(status_code, Some(401 | 403 | 404)) {
                    return Ok(());
                }
                failures += 1;
                if failures >= 5 {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(400 * u64::from(failures))).await;
                continue;
            }
        }
        if !alive(app, gen) {
            return Ok(());
        }
        let status = api
            .get_session(&token, session_id)
            .await
            .map_err(|err| err.to_string())?;
        remember_workspace(app, &status);
        let _ = app.emit("session-status", &status);
        if is_terminal(&status.status) {
            pull_review(app, &token, session_id).await?;
            let _ = app.emit("sessions-changed", json!({ "session_id": session_id }));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

async fn read_events(
    app: &AppHandle,
    api: &api::Api,
    token: &str,
    session_id: &str,
    mut since: u64,
    gen: u64,
) -> Result<u64, ApiError> {
    let response = api.open_events(token, session_id, since).await?;
    let mut stream = response.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        if !alive(app, gen) {
            return Ok(since);
        }
        let chunk = chunk.map_err(|err| ApiError::Network(err.to_string()))?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        if buf.len() > 8 * 1024 * 1024 {
            return Err(ApiError::Other("event stream overflowed".into()));
        }
        since = emit_frames(app, api, token, session_id, &mut buf, since, gen).await?;
    }
    if !buf.trim().is_empty() {
        buf.push_str("\n\n");
        since = emit_frames(app, api, token, session_id, &mut buf, since, gen).await?;
    }
    Ok(since)
}

async fn emit_frames(
    app: &AppHandle,
    api: &api::Api,
    token: &str,
    session_id: &str,
    buf: &mut String,
    mut since: u64,
    gen: u64,
) -> Result<u64, ApiError> {
    for frame in api::drain_frames(buf) {
        let Some((seq, event)) = api::event_from_frame(&frame, since.saturating_add(1)) else {
            continue;
        };
        since = seq;
        if !alive(app, gen) {
            return Ok(since);
        }
        let _ = app.emit(
            "agent-event",
            json!({ "session_id": session_id, "seq": seq, "event": event }),
        );
        let name = api::event_name(&event);
        if name == "approvalrequested" || name == "finished" {
            if let Ok(status) = api.get_session(token, session_id).await {
                remember_workspace(app, &status);
                let _ = app.emit("session-status", &status);
            }
        }
    }
    Ok(since)
}

async fn pull_review(app: &AppHandle, token: &str, session_id: &str) -> Result<(), String> {
    let folder = lock(&app.state::<state::AppState>().folder).clone();
    let Some(folder) = folder else {
        return Ok(());
    };
    let workspace_id = lock(&app.state::<state::AppState>().local).workspace_for(&folder);
    let Some(workspace_id) = workspace_id else {
        return Ok(());
    };
    if let Some(session_workspace) =
        lock(&app.state::<state::AppState>().local).session_workspace(session_id)
    {
        if session_workspace != workspace_id {
            return Err("session belongs to another folder".into());
        }
    }

    let bytes = match api_for(app).get_snapshot(token, &workspace_id).await {
        Ok(bytes) => bytes,
        Err(ApiError::Http { status: 404, .. }) => {
            let _ = app.emit("review", json!({ "session_id": session_id, "files": [] }));
            return Ok(());
        }
        Err(err) => return Err(err.to_string()),
    };

    let dest = std::env::temp_dir().join(format!(
        "loop-review-{}-{}",
        safe_id(&workspace_id),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|dur| dur.as_millis())
            .unwrap_or(0)
    ));
    let folder_for_diff = folder.clone();
    let dest_for_diff = dest.clone();
    let files = tauri::async_runtime::spawn_blocking(
        move || -> Result<Vec<crate::diff::FileChange>, String> {
            if dest_for_diff.exists() {
                std::fs::remove_dir_all(&dest_for_diff).map_err(|err| err.to_string())?;
            }
            std::fs::create_dir_all(&dest_for_diff).map_err(|err| err.to_string())?;
            snapshot::extract_snapshot(&bytes, &dest_for_diff).map_err(|err| err.to_string())?;
            crate::diff::diff_tree(&folder_for_diff, &dest_for_diff).map_err(|err| err.to_string())
        },
    )
    .await
    .map_err(|err| err.to_string())??;

    let app_state = app.state::<state::AppState>();
    if let Some(old) = lock(&app_state.review).replace(Review { folder, dir: dest }) {
        let _ = std::fs::remove_dir_all(old.dir);
    }
    app.emit(
        "review",
        json!({ "session_id": session_id, "files": files }),
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn remember_workspace(app: &AppHandle, status: &api::SessionView) {
    if let Some(workspace_id) = &status.workspace_id {
        lock(&app.state::<state::AppState>().local).set_session_workspace(&status.id, workspace_id);
    }
}

fn api_for(app: &AppHandle) -> api::Api {
    api::Api::with_client(app.state::<state::AppState>().http.clone(), api::API_BASE)
}

fn alive(app: &AppHandle, gen: u64) -> bool {
    app.state::<state::AppState>()
        .watch_gen
        .load(Ordering::SeqCst)
        == gen
}

fn emit_error(app: &AppHandle, session_id: &str, message: impl Into<String>) {
    let _ = app.emit(
        "agent-error",
        json!({ "session_id": session_id, "message": message.into() }),
    );
}

fn safe_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() {
        "ws".into()
    } else {
        cleaned
    }
}
