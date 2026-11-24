#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod diff;
mod files;
mod keychain;
mod snapshot;
mod state;
mod store;
mod watch;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use api::{Api, ApiError, BudgetBody, GoalBody, SessionView};
use state::{lock, AppState};

#[derive(Serialize)]
struct TokenStatus {
    present: bool,
}

#[cfg(test)]
mod token_status_tests {
    use super::TokenStatus;

    #[test]
    fn status_does_not_include_the_secret() {
        let json = serde_json::to_value(TokenStatus { present: true }).unwrap();
        assert_eq!(json, serde_json::json!({"present": true}));
        assert!(json.get("token").is_none());
    }
}

#[derive(Serialize)]
struct FolderInfo {
    path: String,
    name: String,
    workspace_id: Option<String>,
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let dir = app.path().app_data_dir().map_err(boot_err)?;
            let local = store::LocalStore::open(&dir).map_err(boot_err)?;
            let folder = local.last_folder().and_then(|path| {
                let path = PathBuf::from(path);
                path.is_dir().then(|| path.canonicalize().ok()).flatten()
            });
            let http = reqwest::Client::builder()
                .user_agent("loop/0.1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(boot_err)?;
            app.manage(AppState {
                http,
                local: std::sync::Mutex::new(local),
                folder: std::sync::Mutex::new(folder),
                review: std::sync::Mutex::new(None),
                watch: std::sync::Mutex::new(None),
                watch_gen: std::sync::atomic::AtomicU64::new(0),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            token_status,
            save_token,
            clear_token,
            health,
            current_folder,
            set_folder,
            list_dir,
            read_file,
            write_file,
            list_sessions,
            list_models,
            list_agents,
            send,
            approve,
            cancel_session,
            watch_session,
            stop_watch,
            keep_file,
        ])
        .run(tauri::generate_context!())
        .expect("Loop failed to start");
}

fn boot_err(err: impl std::fmt::Display) -> Box<dyn std::error::Error> {
    err.to_string().into()
}

fn api_for(state: &AppState) -> Api {
    Api::with_client(state.http.clone(), api::API_BASE)
}

async fn token() -> Result<String, String> {
    match tauri::async_runtime::spawn_blocking(keychain::get_token)
        .await
        .map_err(|err| err.to_string())?
    {
        Ok(Some(token)) => Ok(token),
        Ok(None) => Err("paste the bootstrap token in settings".into()),
        Err(err) => Err(err),
    }
}

fn folder_info(state: &AppState, path: &Path) -> FolderInfo {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("folder")
        .to_string();
    let workspace_id = lock(&state.local).workspace_for(path);
    FolderInfo {
        path: path.display().to_string(),
        name,
        workspace_id,
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut title: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        title.push('…');
    }
    if title.is_empty() {
        "Session".into()
    } else {
        title
    }
}

#[tauri::command]
async fn token_status() -> Result<TokenStatus, String> {
    let present = tauri::async_runtime::spawn_blocking(keychain::get_token)
        .await
        .map_err(|err| err.to_string())??
        .is_some();
    Ok(TokenStatus { present })
}

#[tauri::command]
async fn save_token(token: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || keychain::set_token(&token))
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn clear_token() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(keychain::clear_token)
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn health(state: State<'_, AppState>) -> Result<(), String> {
    api_for(&state)
        .health()
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn current_folder(state: State<'_, AppState>) -> Option<FolderInfo> {
    let folder = lock(&state.folder).clone()?;
    Some(folder_info(&state, &folder))
}

#[tauri::command]
fn set_folder(app: AppHandle, path: String) -> Result<FolderInfo, String> {
    let canon = PathBuf::from(&path)
        .canonicalize()
        .map_err(|err| err.to_string())?;
    if !canon.is_dir() {
        return Err("not a folder".into());
    }
    watch::stop(&app);
    let app_state = app.state::<AppState>();
    if let Some(old) = lock(&app_state.review).take() {
        let _ = std::fs::remove_dir_all(old.dir);
    }
    *lock(&app_state.folder) = Some(canon.clone());
    lock(&app_state.local).set_last_folder(&canon);
    Ok(folder_info(&app_state, &canon))
}

#[tauri::command]
async fn list_dir(
    state: State<'_, AppState>,
    path: String,
) -> Result<Vec<files::DirEntry>, String> {
    let root = lock(&state.folder)
        .clone()
        .ok_or_else(|| "open a folder first".to_string())?;
    tauri::async_runtime::spawn_blocking(move || files::list_dir(&root, &path))
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn read_file(state: State<'_, AppState>, path: String) -> Result<files::FileContent, String> {
    let root = lock(&state.folder)
        .clone()
        .ok_or_else(|| "open a folder first".to_string())?;
    tauri::async_runtime::spawn_blocking(move || files::read_file(&root, &path))
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn write_file(state: State<'_, AppState>, path: String, text: String) -> Result<(), String> {
    let root = lock(&state.folder)
        .clone()
        .ok_or_else(|| "open a folder first".to_string())?;
    tauri::async_runtime::spawn_blocking(move || files::write_file(&root, &path, &text))
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn list_sessions(state: State<'_, AppState>) -> Result<Vec<SessionView>, String> {
    let folder = lock(&state.folder).clone();
    let workspace_id = folder
        .as_ref()
        .and_then(|path| lock(&state.local).workspace_for(path));
    if folder.is_some() && workspace_id.is_none() {
        return Ok(Vec::new());
    }
    let token = match tauri::async_runtime::spawn_blocking(keychain::get_token)
        .await
        .map_err(|err| err.to_string())?
    {
        Ok(Some(token)) => token,
        Ok(None) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let sessions = api_for(&state)
        .list_sessions(&token)
        .await
        .map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for mut session in sessions {
        if session.workspace_id.is_none() {
            session.workspace_id = lock(&state.local).session_workspace(&session.id);
        }
        let belongs = match (&folder, &workspace_id) {
            (Some(_), Some(id)) => session.workspace_id.as_deref() == Some(id),
            (None, _) => session.workspace_id.is_none(),
            _ => false,
        };
        if !belongs {
            continue;
        }
        if session.title.trim().is_empty() {
            if let Some(note) = lock(&state.local).messages(&session.id).into_iter().next() {
                session.title = first_line(&note.text);
            }
        }
        out.push(session);
    }
    Ok(out)
}

#[tauri::command]
async fn list_models(state: State<'_, AppState>) -> Result<Vec<api::ModelChoice>, String> {
    let token = token().await?;
    api_for(&state)
        .models(&token)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn list_agents(state: State<'_, AppState>) -> Result<Vec<api::AgentChoice>, String> {
    let token = token().await?;
    api_for(&state)
        .agents(&token)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn send(
    state: State<'_, AppState>,
    text: String,
    agent: String,
    mode: String,
    model_alias: Option<String>,
    budget: Option<BudgetBody>,
    session_id: Option<String>,
    after_seq: u64,
) -> Result<SessionView, String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("write a goal first".into());
    }
    let agent = {
        let trimmed = agent.trim();
        if trimmed.is_empty() {
            "main".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let mode = match mode.trim() {
        "orchestrated" => "orchestrated".to_string(),
        "parallel" => "parallel".to_string(),
        "direct" | "" => "direct".to_string(),
        other => return Err(format!("unknown mode {other}")),
    };
    let model_alias = model_alias.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    let budget = budget.filter(|budget| !budget.is_empty());
    if let Some(budget) = &budget {
        budget.validate()?;
    }
    let token = token().await?;
    let folder = lock(&state.folder).clone();
    let workspace_id = push_snapshot(&state, &token, folder.as_deref()).await?;
    let continuing = session_id.as_deref().filter(|id| !id.is_empty());
    if let Some(session_id) = continuing {
        if let Some(bound) = lock(&state.local).session_workspace(session_id) {
            if workspace_id.as_deref() != Some(bound.as_str()) {
                return Err("session belongs to another folder".into());
            }
        }
    }
    let body = GoalBody {
        goal: &text,
        agent: &agent,
        mode: &mode,
        workspace_id: if continuing.is_some() {
            None
        } else {
            workspace_id.as_deref()
        },
        model_alias: model_alias.as_deref(),
        budget,
    };
    let client = api_for(&state);
    let mut view = if let Some(session_id) = continuing {
        client
            .post_message(&token, session_id, &body)
            .await
            .map_err(|err| err.to_string())?
    } else {
        client
            .create_session(&token, &body)
            .await
            .map_err(|err| err.to_string())?
    };
    if view.workspace_id.is_none() {
        view.workspace_id = workspace_id.clone();
    }
    if view.title.trim().is_empty() {
        view.title = first_line(&text);
    }
    {
        let mut local = lock(&state.local);
        local.push_message(&view.id, &text, after_seq);
        if let Some(workspace_id) = &view.workspace_id {
            local.set_session_workspace(&view.id, workspace_id);
        }
    }
    Ok(view)
}

async fn push_snapshot(
    state: &AppState,
    token: &str,
    folder: Option<&Path>,
) -> Result<Option<String>, String> {
    let Some(folder) = folder else {
        return Ok(None);
    };
    let folder_buf = folder.to_path_buf();
    let bytes = tauri::async_runtime::spawn_blocking(move || snapshot::build_snapshot(&folder_buf))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
    let client = api_for(state);
    let mut workspace_id = ensure_workspace(&client, state, token, folder).await?;
    match client.put_snapshot(token, &workspace_id, bytes).await {
        Ok(()) => Ok(Some(workspace_id)),
        Err(ApiError::Http { status: 404, .. }) => {
            lock(&state.local).forget_workspace(folder);
            workspace_id = ensure_workspace(&client, state, token, folder).await?;
            let folder_buf = folder.to_path_buf();
            let bytes =
                tauri::async_runtime::spawn_blocking(move || snapshot::build_snapshot(&folder_buf))
                    .await
                    .map_err(|err| err.to_string())?
                    .map_err(|err| err.to_string())?;
            client
                .put_snapshot(token, &workspace_id, bytes)
                .await
                .map_err(|err| err.to_string())?;
            Ok(Some(workspace_id))
        }
        Err(err) => Err(err.to_string()),
    }
}

async fn ensure_workspace(
    client: &Api,
    state: &AppState,
    token: &str,
    folder: &Path,
) -> Result<String, String> {
    if let Some(id) = lock(&state.local).workspace_for(folder) {
        return Ok(id);
    }
    let name = folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let id = client
        .create_workspace(token, name)
        .await
        .map_err(|err| err.to_string())?;
    lock(&state.local).set_workspace(folder, &id);
    Ok(id)
}

#[tauri::command]
async fn approve(
    state: State<'_, AppState>,
    session_id: String,
    allow: bool,
    reason: String,
    remember: bool,
) -> Result<(), String> {
    let token = token().await?;
    api_for(&state)
        .approve(&token, &session_id, allow, &reason, remember)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn cancel_session(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    let token = token().await?;
    api_for(&state)
        .cancel(&token, &session_id)
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
fn watch_session(app: AppHandle, session_id: String) {
    watch::start(app, session_id);
}

#[tauri::command]
fn stop_watch(app: AppHandle) {
    watch::stop(&app);
}

#[tauri::command]
async fn keep_file(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let (folder, dir) = {
        let review = lock(&state.review);
        let review = review.as_ref().ok_or("nothing to keep")?;
        (review.folder.clone(), review.dir.clone())
    };
    tauri::async_runtime::spawn_blocking(move || diff::keep_file(&folder, &dir, &path))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}
