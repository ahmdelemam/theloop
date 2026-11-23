use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::file::FileMemoryStore;
use crate::types::{MemoryError, MemoryStore};

pub struct OpenedMemory {
    pub store: Arc<dyn MemoryStore>,
    pub tenant_id: String,
    pub user_id: String,
}

#[derive(Debug, Deserialize)]
struct MemoryFile {
    store: String,
    #[serde(default)]
    file: FileSection,
    #[serde(default)]
    scope: ScopeSection,
}

#[derive(Debug, Deserialize)]
struct FileSection {
    #[serde(default)]
    root: String,
}

impl Default for FileSection {
    fn default() -> Self {
        Self {
            root: "./artifacts/memory".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ScopeSection {
    #[serde(default = "local_id")]
    tenant_id: String,
    #[serde(default = "local_id")]
    user_id: String,
}

impl Default for ScopeSection {
    fn default() -> Self {
        Self {
            tenant_id: local_id(),
            user_id: local_id(),
        }
    }
}

fn local_id() -> String {
    "local".into()
}

/// Open the store named in `config/memory.yaml`. Only `file` is implemented.
pub fn open_config(repo_root: &Path) -> Result<OpenedMemory, MemoryError> {
    let path = repo_root.join("config/memory.yaml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| MemoryError::Message(format!("read {}: {e}", path.display())))?;
    let file: MemoryFile = serde_yaml::from_str(&text)
        .map_err(|e| MemoryError::Message(format!("memory.yaml: {e}")))?;
    if file.store != "file" {
        return Err(MemoryError::Unsupported(file.store));
    }
    let root = resolve_root(repo_root, &file.file.root);
    let store = FileMemoryStore::open(root)?;
    Ok(OpenedMemory {
        store: Arc::new(store),
        tenant_id: file.scope.tenant_id,
        user_id: file.scope.user_id,
    })
}

fn resolve_root(repo_root: &Path, configured: &str) -> PathBuf {
    let expanded = if let Some(rest) = configured.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
        rest
    } else {
        configured
    };
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    }
}
