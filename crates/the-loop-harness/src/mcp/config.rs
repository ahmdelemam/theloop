//! `config/mcp.yaml`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::error::HarnessError;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub defer_threshold: usize,
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            defer_threshold: 20,
            servers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    #[serde(flatten)]
    pub transport: McpTransport,
    /// `null` means every tool from the server.
    #[serde(default)]
    pub tools_allow: Option<Vec<String>>,
    #[serde(default)]
    pub optional: bool,
    /// Per-call timeout. Connect itself is capped at 30s.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_timeout() -> u64 {
    120
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Explicit env allowlist. Values may use `${NAME}`.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl Default for McpTransport {
    fn default() -> Self {
        Self::Stdio {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
        }
    }
}

impl McpConfig {
    pub fn load(path: &Path) -> Result<Self, HarnessError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| HarnessError::Config(format!("read {}: {e}", path.display())))?;
        serde_yaml::from_str(&raw).map_err(|e| HarnessError::Config(format!("mcp.yaml: {e}")))
    }
}

/// Substitute `${NAME}` from the process env. Missing names become empty.
pub fn expand_env(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        if let Some(end) = rest.find('}') {
            let name = &rest[..end];
            if let Ok(val) = std::env::var(name) {
                out.push_str(&val);
            }
            rest = &rest[end + 1..];
        } else {
            out.push_str("${");
            break;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_and_http() {
        let cfg: McpConfig = serde_yaml::from_str(
            r#"
defer_threshold: 5
servers:
  git:
    transport: stdio
    command: /bin/echo
    args: ["hi"]
    env:
      TOKEN: "${MISSING_TOKEN}"
    tools_allow: [status]
  remote:
    transport: http
    url: https://example.test/mcp
    optional: true
"#,
        )
        .unwrap();
        assert_eq!(cfg.defer_threshold, 5);
        assert!(cfg.servers["remote"].optional);
        match &cfg.servers["git"].transport {
            McpTransport::Stdio { command, args, env } => {
                assert_eq!(command, "/bin/echo");
                assert_eq!(args, &vec!["hi".to_string()]);
                assert_eq!(expand_env(&env["TOKEN"]), "");
            }
            other => panic!("expected stdio, got {other:?}"),
        }
    }
}
