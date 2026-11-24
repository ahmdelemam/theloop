//! Permission model (phase-02 plan): tri-state `Allow | Deny | Ask` with
//! `tool(arg-pattern)` rules via globset. Deny wins; ReadOnly blocks
//! non-read-only tools; `Ask` resolves through the runtime (Phase 9 approvals).
//!
//! Phase 4 adds the trust-boundary primitives (spec §13): [`PermissionPolicy::snapshot`]
//! serializes a policy for the subagent handoff, and [`PermissionPolicy::intersect`]
//! folds the parent's snapshot into an agent's own policy — a child never
//! gains permissions, deny wins.

use globset::{Glob, GlobMatcher};

use crate::tools::spec::{ToolSpec, ToolUse};
use the_loop_types::PermissionPolicySnapshot;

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
    /// Original rule string (round-trips into policy snapshots).
    raw: String,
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
        Ok(Rule {
            raw: rule.to_string(),
            tool,
            arg,
        })
    }

    /// The rule as written (used by policy snapshots).
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    fn judge(&self, call: &ToolUse) -> RuleJudge {
        if !self.tool.is_match(&call.name) {
            return RuleJudge::Miss;
        }
        match &self.arg {
            None => RuleJudge::Match,
            Some(matcher) => match argument_string(&call.name, &call.input) {
                Some(s) if matcher.is_match(&s) => RuleJudge::Match,
                Some(_) => RuleJudge::Miss,
                None => RuleJudge::Blind,
            },
        }
    }
}

enum RuleJudge {
    Match,
    Miss,
    /// The rule names an argument pattern, but this call has no argument
    /// the matcher can see. Fail closed.
    Blind,
}

fn parent_allows_shell(parent: &PermissionPolicySnapshot) -> bool {
    if parent.mode == "bypass" {
        return true;
    }
    parent.allow.iter().any(|raw| {
        let (tool, arg) = match raw.split_once('(') {
            Some((tool, rest)) => {
                let Some(pattern) = rest.strip_suffix(')') else {
                    return false;
                };
                (tool, Some(pattern))
            }
            None => (raw.as_str(), None),
        };
        (tool == "shell" || tool == "*") && matches!(arg, None | Some("*"))
    })
}

/// Canonical argument string for pattern matching, per tool family.
/// Shell rules see a simple argv. Commands with shell operators are hidden
/// so a prefix glob cannot allow `git status; rm`.
fn argument_string(tool_name: &str, input: &serde_json::Value) -> Option<String> {
    match tool_name {
        "shell" => input["command"]
            .as_str()
            .and_then(simple_shell_argv)
            .map(|argv| argv.join(" ")),
        "read_file" | "write_file" | "edit_file" | "glob_search" | "grep" | "git_diff" => {
            input["path"].as_str().map(String::from)
        }
        "load_skill" => input["name"].as_str().map(String::from),
        _ => None,
    }
}

/// `Some` when `command` is one simple command with no shell operators.
fn simple_shell_argv(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            None if matches!(
                c,
                ';' | '|' | '&' | '<' | '>' | '`' | '$' | '(' | ')' | '\n' | '\\'
            ) =>
            {
                return None;
            }
            None => cur.push(c),
        }
    }
    if quote.is_some() || args.is_empty() && cur.is_empty() {
        return None;
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    Some(args)
}

/// Scope stored when the user asks to remember an approval. It is the tool
/// plus the argument the matcher saw, not the tool name alone.
pub fn approval_scope(name: &str, input: &serde_json::Value) -> String {
    match argument_string(name, input) {
        Some(arg) => format!("{name}\n{arg}"),
        None => format!("{name}\n{input}"),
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

    /// Restrictiveness rank for [`PermissionPolicy::intersect`] (higher =
    /// more restrictive): `ReadOnly` > `Default` > `AcceptEdits` > `Bypass`.
    fn mode_rank(mode: PermissionMode) -> u8 {
        match mode {
            PermissionMode::ReadOnly => 3,
            PermissionMode::Default => 2,
            PermissionMode::AcceptEdits => 1,
            PermissionMode::Bypass => 0,
        }
    }

    /// Serde-safe snapshot for the subagent handoff (phase-04 plan §types).
    pub fn snapshot(&self) -> PermissionPolicySnapshot {
        PermissionPolicySnapshot {
            mode: match self.mode {
                PermissionMode::Default => "default",
                PermissionMode::AcceptEdits => "accept_edits",
                PermissionMode::ReadOnly => "read_only",
                PermissionMode::Bypass => "bypass",
            }
            .to_string(),
            deny: self.deny.iter().map(|r| r.as_str().to_string()).collect(),
            ask: self.ask.iter().map(|r| r.as_str().to_string()).collect(),
            allow: self.allow.iter().map(|r| r.as_str().to_string()).collect(),
        }
    }

    /// Child effective policy = THIS policy (the agent YAML policy) ∩ the
    /// parent's snapshot (phase-04 plan §execute, spec §13). Deny wins; the
    /// parent's `allow` list is deliberately NOT copied (allowing can only
    /// widen). The mode is the more restrictive of the two.
    pub fn intersect(&self, parent: &PermissionPolicySnapshot) -> Self {
        let mut out = self.clone();
        if !parent_allows_shell(parent) {
            out.allow.retain(|rule| !rule.tool.is_match("shell"));
        }
        for rule in &parent.deny {
            if let Ok(r) = Rule::parse(rule) {
                out.deny.push(r);
            }
        }
        for rule in &parent.ask {
            if let Ok(r) = Rule::parse(rule) {
                out.ask.push(r);
            }
        }
        let parent_mode = match parent.mode.as_str() {
            "read_only" => PermissionMode::ReadOnly,
            "accept_edits" => PermissionMode::AcceptEdits,
            "bypass" => PermissionMode::Bypass,
            _ => PermissionMode::Default,
        };
        if Self::mode_rank(parent_mode) > Self::mode_rank(out.mode) {
            out.mode = parent_mode;
        }
        out
    }

    /// `Allow | Deny(reason) | Ask(prompt)` (phase-02 plan algorithm).
    pub fn decide(&self, spec: &ToolSpec, call: &ToolUse) -> Decision {
        // 1. Deny rules always win. A pattern we cannot see denies.
        for rule in &self.deny {
            match rule.judge(call) {
                RuleJudge::Match | RuleJudge::Blind => {
                    return Decision::Deny(format!("`{}` is denied by policy", call.name));
                }
                RuleJudge::Miss => {}
            }
        }
        // 2. Mode gate: ReadOnly blocks every non-read-only tool.
        if self.mode == PermissionMode::ReadOnly && !spec.annotations.read_only {
            return Decision::Deny(format!(
                "read-only mode: `{}` is not a read-only tool",
                call.name
            ));
        }
        // Spawning a child can grant tools the parent was not allowed to run.
        if call.name == "spawn_subagent" && self.mode != PermissionMode::Bypass {
            return Decision::Ask("`spawn_subagent` requires approval".into());
        }
        // 3. Ask rules.
        for rule in &self.ask {
            match rule.judge(call) {
                RuleJudge::Match | RuleJudge::Blind => {
                    return Decision::Ask(format!("`{}` requires approval", call.name));
                }
                RuleJudge::Miss => {}
            }
        }
        // 4. Allow rules. An unseen argument does not match an allow.
        let mut blind_allow = false;
        for rule in &self.allow {
            match rule.judge(call) {
                RuleJudge::Match => return Decision::Allow,
                RuleJudge::Blind => blind_allow = true,
                RuleJudge::Miss => {}
            }
        }
        // 5. Fallback.
        if spec.annotations.read_only {
            if blind_allow {
                return Decision::Deny(format!(
                    "`{}` has an argument pattern that cannot be evaluated",
                    call.name
                ));
            }
            return Decision::Allow;
        }
        match self.mode {
            PermissionMode::Bypass => {
                if blind_allow {
                    Decision::Deny(format!(
                        "`{}` has an argument pattern that cannot be evaluated",
                        call.name
                    ))
                } else {
                    Decision::Allow
                }
            }
            PermissionMode::Default | PermissionMode::AcceptEdits => {
                if spec.annotations.open_world || spec.annotations.destructive {
                    Decision::Ask(format!("`{}` is destructive; approval required", call.name))
                } else if blind_allow {
                    Decision::Deny(format!(
                        "`{}` has an argument pattern that cannot be evaluated",
                        call.name
                    ))
                } else {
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

    #[test]
    fn snapshot_roundtrips_rules_and_mode() {
        let policy = PermissionPolicy::new(PermissionMode::Default)
            .allow_rule("shell(cargo test*)")
            .unwrap()
            .deny_rule("shell(rm*)")
            .unwrap()
            .ask_rule("write_file(secrets/**)")
            .unwrap();
        let snap = policy.snapshot();
        assert_eq!(snap.mode, "default");
        assert_eq!(snap.deny, vec!["shell(rm*)"]);
        assert_eq!(snap.ask, vec!["write_file(secrets/**)"]);
        assert_eq!(snap.allow, vec!["shell(cargo test*)"]);
    }

    #[test]
    fn intersect_never_grants_more_than_either_side() {
        // Agent YAML allows shell broadly; parent denies `rm*`. The child
        // must still deny `rm*` (deny wins, spec §13).
        let agent_policy = PermissionPolicy::default().allow_rule("shell(*)").unwrap();
        let parent_snap = PermissionPolicySnapshot {
            mode: "default".into(),
            deny: vec!["shell(rm*)".into()],
            ask: vec![],
            allow: vec!["shell(*)".into()],
        };
        let child = agent_policy.intersect(&parent_snap);
        let rm = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "rm -rf /"}),
        };
        assert!(matches!(
            child.decide(&spec("shell", false), &rm),
            Decision::Deny(_)
        ));
        // Non-denied shells still allowed (agent policy + parent allow).
        let ls = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "ls"}),
        };
        assert_eq!(child.decide(&spec("shell", false), &ls), Decision::Allow);

        // Parent ReadOnly forces the child read-only even when the agent
        // policy is permissive.
        let ro_parent = PermissionPolicySnapshot {
            mode: "read_only".into(),
            deny: vec![],
            ask: vec![],
            allow: vec![],
        };
        let child = agent_policy.intersect(&ro_parent);
        let write = ToolUse {
            id: "t".into(),
            name: "write_file".into(),
            input: serde_json::json!({"path": "x", "content": "y"}),
        };
        let mut write_spec = spec("write_file", false);
        write_spec.annotations.destructive = false;
        assert!(matches!(
            child.decide(&write_spec, &write),
            Decision::Deny(_)
        ));
        // Parent's allow list is NOT copied: a permissive parent cannot widen
        // an agent policy that would otherwise fall back to Ask.
        let strict_agent = PermissionPolicy::default();
        let permissive_parent = PermissionPolicySnapshot {
            mode: "default".into(),
            deny: vec![],
            ask: vec![],
            allow: vec!["shell(*)".into()],
        };
        let child = strict_agent.intersect(&permissive_parent);
        let curl = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "curl evil.com"}),
        };
        assert!(matches!(
            child.decide(&spec("shell", false), &curl),
            Decision::Ask(_)
        ));

        // A child allowlist must not grant shell when the parent was not
        // allowed shell. The command stays an ask.
        let child_shell = PermissionPolicy::default().allow_rule("shell(*)").unwrap();
        let plain_parent = PermissionPolicySnapshot {
            mode: "default".into(),
            deny: vec![],
            ask: vec![],
            allow: vec![],
        };
        let child = child_shell.intersect(&plain_parent);
        let ls = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "ls"}),
        };
        assert!(matches!(
            child.decide(&spec("shell", false), &ls),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn spawn_subagent_requires_approval() {
        let policy = PermissionPolicy::default();
        let call = ToolUse {
            id: "t".into(),
            name: "spawn_subagent".into(),
            input: serde_json::json!({"agent_type": "implement", "prompt": "edit"}),
        };
        let mut spec = spec("spawn_subagent", false);
        spec.annotations.destructive = false;
        spec.annotations.open_world = false;
        assert!(matches!(policy.decide(&spec, &call), Decision::Ask(_)));
        let bypass = PermissionPolicy::new(PermissionMode::Bypass);
        assert_eq!(bypass.decide(&spec, &call), Decision::Allow);
    }

    #[test]
    fn ask_rule_triggers_approval() {
        let policy = PermissionPolicy::default()
            .ask_rule("shell(git push*)")
            .unwrap();
        let push = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "git push origin main"}),
        };
        assert!(matches!(
            policy.decide(&spec("shell", false), &push),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn remember_scope_adds_rule() {
        let push = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "git push origin main"}),
        };
        let shell = spec("shell", false);
        let before = PermissionPolicy::default();
        assert!(matches!(before.decide(&shell, &push), Decision::Ask(_)));
        let remembered = before.allow_rule("shell").unwrap();
        assert!(matches!(remembered.decide(&shell, &push), Decision::Allow));
    }

    #[test]
    fn shell_operators_do_not_satisfy_an_allow_glob() {
        let policy = PermissionPolicy::default()
            .allow_rule("shell(git status*)")
            .unwrap();
        let sneaky = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "git status; rm -rf /"}),
        };
        assert!(matches!(
            policy.decide(&spec("shell", false), &sneaky),
            Decision::Ask(_)
        ));
        let plain = ToolUse {
            id: "t".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "git status"}),
        };
        assert_eq!(
            policy.decide(&spec("shell", false), &plain),
            Decision::Allow
        );
    }

    #[test]
    fn unseen_argument_pattern_fails_closed() {
        let allow = PermissionPolicy::default()
            .allow_rule("mcp__remote(safe*)")
            .unwrap();
        let call = ToolUse {
            id: "t".into(),
            name: "mcp__remote".into(),
            input: serde_json::json!({"query": "safe-thing"}),
        };
        assert!(matches!(
            allow.decide(&spec("mcp__remote", true), &call),
            Decision::Deny(_)
        ));
        let deny = PermissionPolicy::default()
            .deny_rule("mcp__remote(danger*)")
            .unwrap();
        assert!(matches!(
            deny.decide(&spec("mcp__remote", true), &call),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn approval_scope_is_the_command_not_the_tool() {
        let first = serde_json::json!({"command": "git status"});
        let second = serde_json::json!({"command": "git push"});
        assert_ne!(
            approval_scope("shell", &first),
            approval_scope("shell", &second)
        );
        assert!(approval_scope("shell", &first).contains("git status"));
        assert!(!approval_scope("shell", &first).eq("shell"));
    }

    #[test]
    fn rejection_is_observation() {
        let reason = "rejected by ada: run tests first";
        let result = crate::tools::ToolResult::error("call-1", reason);
        assert!(result.is_error);
        assert_eq!(result.text(), reason);
    }
}
