use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::snapshot::{self, SnapshotError};

const MAX_TEXT: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: String,
    pub binary: bool,
    pub truncated: bool,
    pub before: String,
    pub after: String,
    pub before_size: u64,
    pub after_size: u64,
}

/// Files in the snapshot that differ from the local folder.
/// Local files that are absent from the snapshot are not reported and are not deleted.
pub fn diff_tree(local_root: &Path, extract_root: &Path) -> Result<Vec<FileChange>, SnapshotError> {
    let local_root = local_root.canonicalize()?;
    let extract_root = extract_root.canonicalize()?;
    let mut paths = Vec::new();
    collect(&extract_root, &mut paths)?;
    paths.sort();

    let mut changes = Vec::new();
    for path in paths {
        let rel = snapshot::rel_unix(&extract_root, &path)?;
        let rel_path = snapshot::safe_rel(Path::new(&rel))
            .ok_or_else(|| SnapshotError::UnsafePath(rel.clone()))?;
        let after = fs::read(&path)?;
        let local_path = local_root.join(&rel_path);
        let before = if local_path.exists() {
            match local_path.canonicalize() {
                Ok(canon) if canon.starts_with(&local_root) && canon.is_file() => fs::read(canon)?,
                Ok(canon) if canon.starts_with(&local_root) => continue,
                _ => continue,
            }
        } else {
            Vec::new()
        };
        if local_path.exists() && before == after {
            continue;
        }
        let kind = if local_path.exists() {
            "modified"
        } else {
            "added"
        };
        let (binary, truncated, before_text, after_text) = preview(&before, &after);
        changes.push(FileChange {
            path: rel,
            kind: kind.to_string(),
            binary,
            truncated,
            before: before_text,
            after: after_text,
            before_size: before.len() as u64,
            after_size: after.len() as u64,
        });
    }
    Ok(changes)
}

/// Copy one snapshot file onto the local folder. Never deletes local files.
pub fn keep_file(
    local_root: &Path,
    extract_root: &Path,
    relative: &str,
) -> Result<(), SnapshotError> {
    let rel = snapshot::safe_rel(Path::new(relative))
        .ok_or_else(|| SnapshotError::UnsafePath(relative.into()))?;
    let local_root = local_root.canonicalize()?;
    let extract_root = extract_root.canonicalize()?;
    let src = extract_root.join(&rel);
    let src_canon = src
        .canonicalize()
        .map_err(|_| SnapshotError::NotInSnapshot)?;
    if !src_canon.starts_with(&extract_root) || !src_canon.is_file() {
        return Err(SnapshotError::NotInSnapshot);
    }
    let dst = local_root.join(&rel);
    let parent = dst
        .parent()
        .ok_or_else(|| SnapshotError::UnsafePath(relative.into()))?;
    fs::create_dir_all(parent)?;
    let parent_canon = parent.canonicalize()?;
    if !parent_canon.starts_with(&local_root) {
        return Err(SnapshotError::UnsafePath(relative.into()));
    }
    fs::copy(&src_canon, &dst)?;
    Ok(())
}

fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), SnapshotError> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if snapshot::is_skipped(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        } else if kind.is_dir() {
            collect(&path, out)?;
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn preview(before: &[u8], after: &[u8]) -> (bool, bool, String, String) {
    if is_binary(before) || is_binary(after) {
        return (true, false, String::new(), String::new());
    }
    let before = String::from_utf8(before.to_vec()).unwrap_or_default();
    let after = String::from_utf8(after.to_vec()).unwrap_or_default();
    let truncated = before.len() > MAX_TEXT || after.len() > MAX_TEXT;
    (false, truncated, clip(&before), clip(&after))
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn clip(text: &str) -> String {
    if text.len() <= MAX_TEXT {
        return text.to_string();
    }
    let mut end = MAX_TEXT;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{build_snapshot, extract_snapshot};

    #[test]
    fn local_only_files_are_not_deletions() {
        let local = tempfile::tempdir().unwrap();
        let root = local.path();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("keep.txt"), b"local").unwrap();
        fs::write(root.join("sub/changed.txt"), b"old").unwrap();

        let remote = tempfile::tempdir().unwrap();
        fs::create_dir(remote.path().join("sub")).unwrap();
        fs::write(remote.path().join("sub/changed.txt"), b"new").unwrap();
        fs::write(remote.path().join("added.txt"), b"hi").unwrap();
        fs::write(remote.path().join("keep.txt"), b"local").unwrap();
        let bytes = build_snapshot(remote.path()).unwrap();

        let extract = tempfile::tempdir().unwrap();
        let dest = extract.path().join("out");
        extract_snapshot(&bytes, &dest).unwrap();
        let changes = diff_tree(root, &dest).unwrap();
        let paths: Vec<_> = changes.iter().map(|change| change.path.as_str()).collect();
        assert!(paths.contains(&"sub/changed.txt"));
        assert!(paths.contains(&"added.txt"));
        assert!(!paths.iter().any(|path| path.contains("keep")));

        keep_file(root, &dest, "added.txt").unwrap();
        keep_file(root, &dest, "sub/changed.txt").unwrap();
        assert_eq!(fs::read(root.join("added.txt")).unwrap(), b"hi");
        assert_eq!(fs::read(root.join("sub/changed.txt")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("keep.txt")).unwrap(), b"local");
    }

    #[test]
    fn undo_is_not_writing_and_keep_rejects_escape() {
        let local = tempfile::tempdir().unwrap();
        fs::write(local.path().join("keep.txt"), b"local").unwrap();
        let extract = tempfile::tempdir().unwrap();
        fs::write(extract.path().join("added.txt"), b"hi").unwrap();
        let err = keep_file(local.path(), extract.path(), "../keep.txt").unwrap_err();
        assert!(matches!(err, SnapshotError::UnsafePath(_)));
        assert_eq!(fs::read(local.path().join("keep.txt")).unwrap(), b"local");
        assert!(!local.path().join("added.txt").exists());
    }
}
