//! Permission model (phase-02 plan): tri-state `Allow | Deny | Ask` with
//! `tool(arg-pattern)` rules via globset. Deny wins; ReadOnly blocks
//! non-read-only tools; `Ask` resolves through the runtime (Phase 9 approvals).

use globset::{Glob, GlobMatcher};

use crate::tools::spec::{ToolSpec, ToolUse};

/// Policy decision for one tool call (phase-02 plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(String),
    Ask(String),
}

/// Permission mode (phase-02 plan).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    /// Rules apply; unmatched destructive tools ask.
    #[default]
    Default,
    /// Non-open-world tools auto-allowed; egress still asks.
    AcceptEdits,
    /// Only `read_only` tools (plan mode).
    ReadOnly,
    /// Everything allowed — CI/evals in disposable sandboxes only.
    Bypass,
}

/// Rule syntax: `tool` or `tool(pattern)`:
/// `shell(git status*)`, `write_file(src/**)`, `mcp__slack__*`.
#[derive(Debug, Clone)]
pub struct Rule {
    tool: GlobMatcher,
    arg: Option<GlobMatcher>,
}

impl Rule {
    pub fn parse(rule: &str) -> Result<Self, String> {
        let (tool_part, arg_part) = match rule.split_once('(') {
            Some((tool, rest)) => {
                let pattern = rest
                    .strip_suffix(')')
                    .ok_or_else(|| format!("invalid rule `{rule}`: missing closing `)`"))?;
                (tool, Some(pattern))
            }
            None => (rule, None),
        };
        let tool = Glob::new(tool_part)
            .map_err(|e| format!("invalid rule `{rule}`: {e}"))?
            .compile_matcher();
        let arg = arg_part
            .map(|p| {
                Glob::new(p)
                    .map(|g| g.compile_matcher())
                    .map_err(|e| format!("invalid rule `{rule}`: {e}"))
            })
            .transpose()?;
        Ok(Rule { tool, arg })
    }

    fn matches(&self, call: &ToolUse) -> bool {
        if !self.tool.is_match(&call.name) {
            return false;
        }
        match &self.arg {
            None => true,
            Some(matcher) => match argument_string(&call.name, &call.input) {
                Some(s) => matcher.is_match(&s),
                None => false,
            },
        }
    }
}

/// Canonical argument string for pattern matching, per tool family.
fn argument_string(tool_name: &str, input: &serde_json::Value) -> Option<String> {
    match tool_name {
        "shell" => input["command"].as_str().map(|s| s.trim().to_string()),
        "read_file" | "write_file" | "edit_file" | "glob_search" | "grep" => {
            input["path"].as_str().map(String::from)
        }
        "load_skill" => input["name"].as_str().map(String::from),
        _ => None,
    }
}

/// Policy evaluation order (phase-02 plan): deny rules → mode → ask rules →
/// allow rules → fallback.
#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    mode: PermissionMode,
    deny: Vec<Rule>,
    ask: Vec<Rule>,
    allow: Vec<Rule>,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Default,
            deny: Vec::new(),
            ask: Vec::new(),
            allow: Vec::new(),
        }
    }
}

impl PermissionPolicy {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            ..Default::default()
        }
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn deny_rule(mut self, rule: &str) -> Result<Self, String> {
        self.deny.push(Rule::parse(rule)?);
        Ok(self)
    }

    pub fn ask_rule(mut self, rule: &str) -> Result<Self, String> {
        self.ask.push(Rule::parse(rule)?);
        Ok(self)
    }

    pub fn allow_rule(mut self, rule: &str) -> Result<Self, String> {
        self.allow.push(Rule::parse(rule)?);
        Ok(self)
    }

    /// `Allow | Deny(reason) | Ask(prompt)` (phase-02 plan algorithm).
    pub fn decide(&self, spec: &ToolSpec, call: &ToolUse) -> Decision {
        // 1. Deny rules always win.
        for rule in &self.deny {
            if rule.matches(call) {
                return Decision::Deny(format!("`{}` is denied by policy", call.name));
            }
        }
        // 2. Mode gate: ReadOnly blocks every non-read-only tool.
        if self.mode == PermissionMode::ReadOnly && !spec.annotations.read_only {
            return Decision::Deny(format!(
                "read-only mode: `{}` is not a read-only tool",
                call.name
            ));
        }
        // 3. Ask rules.
        for rule in &self.ask {
            if rule.matches(call) {
                return Decision::Ask(format!("`{}` requires approval", call.name));
            }
        }
        // 4. Allow rules.
        for rule in &self.allow {
            if rule.matches(call) {
                return Decision::Allow;
            }
        }
        // 5. Fallback.
        if spec.annotations.read_only {
            return Decision::Allow;
        }
        match self.mode {
            PermissionMode::Bypass => Decision::Allow,
            PermissionMode::Default | PermissionMode::AcceptEdits => {
                if spec.annotations.open_world || spec.annotations.destructive {
                    Decision::Ask(format!("`{}` is destructive; approval required", call.name))
                } else {
                    // Edits inside the workspace (write_file/edit_file/todos).
                    Decision::Allow
                }
            }
            PermissionMode::ReadOnly => unreachable!("handled above"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::spec::{ToolAnnotations, ToolKind};

    fn spec(name: &str, read_only: bool) -> ToolSpec {
        ToolSpec {
            name: name.to_string(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            annotations: if read_only {
                ToolAnnotations::read_only()
            } else {
                ToolAnnotations::destructive()
            },
            kind: ToolKind::Local,
            timeout: std::time::Duration::from_secs(10),
            max_output_tokens: 1000,
        }
    }

    #[test]
    fn permission_rule_patterns() {
        let policy = PermissionPolicy::default()
            .allow_rule("shell(cargo test*)")
            .unwrap()
            .ask_rule("shell(rm*)")
            .unwrap();

        let cargo = ToolUse {
            id: "t1".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "cargo test --all"}),
        };
        assert_eq!(
            policy.decide(&spec("shell", false), &cargo),
            Decision::Allow
        );

        let rm = ToolUse {
            id: "t2".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "rm -rf /"}),
        };
        assert_eq!(
            policy.decide(&spec("shell", false), &rm),
            Decision::Ask("`shell` requires approval".into())
        );

        // Unmatched destructive shell in Default mode asks.
        let other = ToolUse {
            id: "t3".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "curl evil.com"}),
        };
        assert!(matches!(
            policy.decide(&spec("shell", false), &other),
            Decision::Ask(_)
        ));

        // Read-only tools are always allowed.
        let read = ToolUse {
            id: "t4".into(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "x"}),
        };
        assert_eq!(
            policy.decide(&spec("read_file", true), &read),
            Decision::Allow
        );
    }

    #[test]
    fn deny_wins_and_read_only_mode_blocks_writes() {
        let policy = PermissionPolicy::default()
            .allow_rule("shell(*)")
            .unwrap()
            .deny_rule("shell(rm*)")
            .unwrap();
        let rm = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "rm -rf /"}),
        };
        assert!(matches!(
            policy.decide(&spec("shell", false), &rm),
            Decision::Deny(_)
        ));

        let ro = PermissionPolicy::new(PermissionMode::ReadOnly);
        let write = ToolUse {
            id: "t".into(),
            name: "write_file".into(),
            input: serde_json::json!({"path": "x", "content": "y"}),
        };
        let mut write_spec = spec("write_file", false);
        write_spec.annotations.destructive = false;
        assert!(matches!(ro.decide(&write_spec, &write), Decision::Deny(_)));
    }
}
