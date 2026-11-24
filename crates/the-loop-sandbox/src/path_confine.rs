//! Keep a tool path inside a workspace after normalization.

use std::path::{Component, Path, PathBuf};

use crate::backend::SandboxError;

/// Lexical join of `path` onto `root`. Absolute inputs are not joined;
/// `..` cannot leave `root`.
pub fn confine_lexical(root: &str, path: &str) -> Result<String, SandboxError> {
    if root.is_empty() || path.is_empty() || root.contains('\0') || path.contains('\0') {
        return Err(SandboxError::Traversal("path escapes sandbox".into()));
    }
    let root_path = Path::new(root);
    let input = Path::new(path);
    let combined = if input.is_absolute() {
        input.to_path_buf()
    } else {
        root_path.join(input)
    };
    let mut normalized = PathBuf::new();
    for comp in combined.components() {
        match comp {
            Component::Prefix(_) => {
                return Err(SandboxError::Traversal("path escapes sandbox".into()));
            }
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(seg) => normalized.push(seg),
        }
    }
    if normalized != root_path && !normalized.starts_with(root_path) {
        return Err(SandboxError::Traversal("path escapes sandbox".into()));
    }
    Ok(normalized.to_string_lossy().into_owned())
}

/// Resolve `path` against an existing host workspace and reject anything
/// whose canonical ancestor is outside that workspace.
pub fn resolve_host(root: &Path, path: &str) -> Result<PathBuf, SandboxError> {
    if path.is_empty() || path.contains('\0') {
        return Err(SandboxError::Traversal("path escapes sandbox".into()));
    }
    let root = std::fs::canonicalize(root).map_err(SandboxError::Io)?;
    let root_text = root.to_string_lossy().into_owned();
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        root.join(path)
    };
    let lexical = confine_lexical(&root_text, &candidate.to_string_lossy())?;
    let candidate = PathBuf::from(&lexical);
    let mut ancestor = candidate.clone();
    while !ancestor.exists() && ancestor.pop() {}
    let canonical_ancestor = std::fs::canonicalize(&ancestor).map_err(SandboxError::Io)?;
    if canonical_ancestor != root && !canonical_ancestor.starts_with(&root) {
        return Err(SandboxError::Traversal("path escapes sandbox".into()));
    }
    let tail = candidate
        .strip_prefix(&ancestor)
        .unwrap_or_else(|_| Path::new(""))
        .to_path_buf();
    let resolved = if tail.as_os_str().is_empty() {
        canonical_ancestor
    } else {
        canonical_ancestor.join(tail)
    };
    let resolved = PathBuf::from(confine_lexical(&root_text, &resolved.to_string_lossy())?);
    if resolved != root && !resolved.starts_with(&root) {
        return Err(SandboxError::Traversal("path escapes sandbox".into()));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_container_paths_stay_in_workspace() {
        assert_eq!(confine_lexical("/workspace", ".").unwrap(), "/workspace");
        assert_eq!(
            confine_lexical("/workspace", "src/main.rs").unwrap(),
            "/workspace/src/main.rs"
        );
        assert_eq!(
            confine_lexical("/workspace", "/workspace/a/../b").unwrap(),
            "/workspace/b"
        );
        assert!(confine_lexical("/workspace", "/etc/passwd").is_err());
        assert!(confine_lexical("/workspace", "../../etc/passwd").is_err());
        assert!(confine_lexical("/workspace", "/workspace/../../etc").is_err());
        assert!(confine_lexical("/workspace", "/workspace-evil").is_err());
    }

    #[test]
    fn host_absolute_and_dotdot_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("inside.txt"), b"ok").unwrap();
        let outside = tmp.path().join("secret.txt");
        std::fs::write(&outside, b"no").unwrap();

        let inside = resolve_host(&workspace, "inside.txt").unwrap();
        assert_eq!(std::fs::read(&inside).unwrap(), b"ok");
        assert!(resolve_host(&workspace, "/etc/passwd").is_err());
        assert!(resolve_host(&workspace, "../secret.txt").is_err());
        assert!(resolve_host(&workspace, &outside.display().to_string()).is_err());

        std::os::unix::fs::symlink(&outside, workspace.join("link.txt")).unwrap();
        assert!(resolve_host(&workspace, "link.txt").is_err());
    }
}
