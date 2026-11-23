//! `mcp__{server}__{tool}` names. Providers cap tool names at 64 characters;
//! longer names keep a short hash suffix so two tools do not collapse.

use sha2::{Digest, Sha256};

pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    let raw = format!("mcp__{server}__{tool}");
    if raw.len() <= 64 {
        return raw;
    }
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    let suffix = &hex[..6];
    let keep = 64 - 1 - suffix.len();
    format!("{}_{suffix}", &raw[..keep])
}

/// `*` is a wildcard. A pattern with no star is an exact match.
pub fn tool_name_matches(pattern: &str, name: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == name;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = name;
    if !rest.starts_with(parts[0]) {
        return false;
    }
    rest = &rest[parts[0].len()..];
    for (i, part) in parts.iter().enumerate().skip(1) {
        if part.is_empty() {
            if i == parts.len() - 1 {
                return true;
            }
            continue;
        }
        if i == parts.len() - 1 {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(idx) => rest = &rest[idx + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn tool_name_prefix() {
        assert_eq!(mcp_tool_name("git", "status"), "mcp__git__status");
        let long_tool = "x".repeat(80);
        let name = mcp_tool_name("git", &long_tool);
        assert_eq!(name.len(), 64);
        assert!(name.starts_with("mcp__git__"));
        let other = mcp_tool_name("git", &"y".repeat(80));
        assert_ne!(name, other);

        let mut back = BTreeMap::new();
        back.insert(name.clone(), ("git".to_string(), long_tool));
        assert_eq!(back.get(&name).unwrap().0, "git");
    }

    #[test]
    fn glob_allowlist() {
        assert!(tool_name_matches("mcp__git__*", "mcp__git__status"));
        assert!(!tool_name_matches("mcp__git__*", "mcp__slack__post"));
        assert!(tool_name_matches("read_file", "read_file"));
        assert!(!tool_name_matches("read_file", "read_file_extra"));
    }
}
