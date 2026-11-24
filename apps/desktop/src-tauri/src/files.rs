use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::snapshot;

const MAX_OPEN: u64 = 1_000_000;

#[derive(Debug, Clone, Serialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileContent {
    pub path: String,
    pub binary: bool,
    pub truncated: bool,
    pub editable: bool,
    pub text: String,
}

pub fn list_dir(root: &Path, rel: &str) -> Result<Vec<DirEntry>, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let dir = if rel.is_empty() {
        root.clone()
    } else {
        let joined = resolve_existing(&root, rel)?;
        if !joined.is_dir() {
            return Err("not a directory".into());
        }
        joined
    };
    let mut entries = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name_os = entry.file_name();
        if snapshot::is_skipped(&name_os) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let is_dir = if kind.is_symlink() {
            match path.canonicalize() {
                Ok(canon) if canon.starts_with(&root) => canon.is_dir(),
                _ => continue,
            }
        } else if kind.is_dir() {
            true
        } else if kind.is_file() {
            false
        } else {
            continue;
        };
        let name = name_os
            .to_str()
            .ok_or("file name is not utf-8")?
            .to_string();
        let rel_path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        entries.push(DirEntry {
            name,
            path: rel_path,
            is_dir,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

pub fn read_file(root: &Path, rel: &str) -> Result<FileContent, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let path = resolve_existing(&root, rel)?;
    if !path.is_file() {
        return Err("not a file".into());
    }
    let len = fs::metadata(&path).map_err(|e| e.to_string())?.len();
    let file = File::open(&path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.take(MAX_OPEN + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    let truncated = len > MAX_OPEN || buf.len() as u64 > MAX_OPEN;
    if truncated {
        buf.truncate(MAX_OPEN as usize);
    }
    if buf.contains(&0) || std::str::from_utf8(&buf).is_err() {
        return Ok(FileContent {
            path: rel.to_string(),
            binary: true,
            truncated,
            editable: false,
            text: String::new(),
        });
    }
    let mut text = String::from_utf8(buf).map_err(|e| e.to_string())?;
    if truncated {
        while !text.is_empty() && !text.is_char_boundary(text.len()) {
            text.pop();
        }
    }
    Ok(FileContent {
        path: rel.to_string(),
        binary: false,
        truncated,
        editable: !truncated,
        text,
    })
}

pub fn write_file(root: &Path, rel: &str, text: &str) -> Result<(), String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let rel_path = check_rel(rel)?;
    if rel_path.as_os_str().is_empty() {
        return Err("path escapes the folder".into());
    }
    let target = root.join(&rel_path);
    if target.exists() {
        let canon = target.canonicalize().map_err(|e| e.to_string())?;
        if !canon.starts_with(&root) {
            return Err("path escapes the folder".into());
        }
        let len = fs::metadata(&canon).map_err(|e| e.to_string())?.len();
        if len > MAX_OPEN {
            return Err("file is too large to save from the editor".into());
        }
        fs::write(&canon, text).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let parent_canon = parent.canonicalize().map_err(|e| e.to_string())?;
        if !parent_canon.starts_with(&root) {
            return Err("path escapes the folder".into());
        }
    }
    fs::write(&target, text).map_err(|e| e.to_string())
}

fn resolve_existing(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = check_rel(rel)?;
    if rel_path.as_os_str().is_empty() {
        return Err("path escapes the folder".into());
    }
    let joined = root.join(rel_path);
    let canon = joined.canonicalize().map_err(|e| e.to_string())?;
    if !canon.starts_with(root) {
        return Err("path escapes the folder".into());
    }
    Ok(canon)
}

fn check_rel(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Ok(PathBuf::new());
    }
    snapshot::safe_rel(Path::new(rel)).ok_or_else(|| "path escapes the folder".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_skips_snapshot_names_and_rejects_escape() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("node_modules")).unwrap();
        fs::write(dir.path().join("node_modules/x.js"), b"z").unwrap();
        fs::write(dir.path().join(".DS_Store"), b"x").unwrap();
        fs::write(dir.path().join("main.rs"), b"fn main() {}\n").unwrap();
        let entries = list_dir(dir.path(), "").unwrap();
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["main.rs"]);
        let err = read_file(dir.path(), "../Cargo.toml").unwrap_err();
        assert!(err.contains("escapes"));
    }
}
