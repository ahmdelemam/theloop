use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserNote {
    pub text: String,
    pub after_seq: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    folders: BTreeMap<String, String>,
    #[serde(default)]
    sessions: BTreeMap<String, String>,
    #[serde(default)]
    messages: BTreeMap<String, Vec<UserNote>>,
    #[serde(default)]
    last_folder: Option<String>,
}

pub struct LocalStore {
    path: PathBuf,
    data: Data,
}

impl LocalStore {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join("state.json");
        let data = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        Ok(Self { path, data })
    }

    fn save(&self) -> Result<(), String> {
        let raw = serde_json::to_vec_pretty(&self.data).map_err(|e| e.to_string())?;
        fs::write(&self.path, raw).map_err(|e| e.to_string())
    }

    pub fn workspace_for(&self, folder: &Path) -> Option<String> {
        self.data.folders.get(&folder_key(folder)).cloned()
    }

    pub fn set_workspace(&mut self, folder: &Path, id: &str) {
        self.data.folders.insert(folder_key(folder), id.to_string());
        let _ = self.save();
    }

    pub fn forget_workspace(&mut self, folder: &Path) {
        self.data.folders.remove(&folder_key(folder));
        let _ = self.save();
    }

    pub fn session_workspace(&self, session_id: &str) -> Option<String> {
        self.data.sessions.get(session_id).cloned()
    }

    pub fn set_session_workspace(&mut self, session_id: &str, workspace_id: &str) {
        self.data
            .sessions
            .insert(session_id.to_string(), workspace_id.to_string());
        let _ = self.save();
    }

    pub fn messages(&self, session_id: &str) -> Vec<UserNote> {
        self.data
            .messages
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn push_message(&mut self, session_id: &str, text: &str, after_seq: u64) {
        self.data
            .messages
            .entry(session_id.to_string())
            .or_default()
            .push(UserNote {
                text: text.to_string(),
                after_seq,
            });
        let _ = self.save();
    }

    pub fn set_last_folder(&mut self, folder: &Path) {
        self.data.last_folder = Some(folder_key(folder));
        let _ = self.save();
    }

    pub fn last_folder(&self) -> Option<String> {
        self.data.last_folder.clone()
    }
}

fn folder_key(folder: &Path) -> String {
    folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf())
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_folder_workspace_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("proj");
        fs::create_dir(&folder).unwrap();
        let mut store = LocalStore::open(dir.path()).unwrap();
        store.set_workspace(&folder, "ws1");
        store.push_message("s1", "fix it", 4);
        store.set_session_workspace("s1", "ws1");
        store.set_last_folder(&folder);
        drop(store);

        let store = LocalStore::open(dir.path()).unwrap();
        assert_eq!(store.workspace_for(&folder).as_deref(), Some("ws1"));
        assert_eq!(store.session_workspace("s1").as_deref(), Some("ws1"));
        assert_eq!(
            store.messages("s1"),
            vec![UserNote {
                text: "fix it".into(),
                after_seq: 4,
            }]
        );
        assert_eq!(
            store.last_folder().as_deref(),
            Some(folder.canonicalize().unwrap().to_str().unwrap())
        );
    }
}
