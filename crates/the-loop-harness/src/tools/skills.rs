//! Agent Skills: progressive disclosure (spec §6.3, agentskills.io format).
//!
//! `config/skills/<name>/SKILL.md` with YAML frontmatter (`name`,
//! `description`, optional `allowed-tools`). Only `name + description` go in
//! the system prompt; `load_skill` returns the body on demand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::HarnessError;
use crate::tools::spec::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec, schema_object};

#[derive(Debug, Clone, Deserialize)]
struct SkillFrontmatter {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    #[allow(dead_code)]
    allowed_tools: Option<Vec<String>>,
}

/// One indexed skill.
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

/// All skills under a skills directory, sorted by name (deterministic).
#[derive(Debug, Clone, Default)]
pub struct SkillsIndex {
    skills: BTreeMap<String, SkillEntry>,
}

impl SkillsIndex {
    /// Scan `dir/*/SKILL.md`; malformed or nameless skills are skipped with a
    /// warning (a bad skill must not break startup).
    pub fn load(dir: impl AsRef<Path>) -> Result<Self, HarnessError> {
        let dir = dir.as_ref();
        let mut index = SkillsIndex::default();
        if !dir.is_dir() {
            return Ok(index);
        }
        let mut subdirs: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort(); // deterministic
        for skill_dir in subdirs {
            let skill_md = skill_dir.join("SKILL.md");
            let content = match std::fs::read_to_string(&skill_md) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let Some((frontmatter, _body)) = split_frontmatter(&content) else {
                tracing::warn!(
                    "skill {} has no YAML frontmatter; skipped",
                    skill_md.display()
                );
                continue;
            };
            let fm: SkillFrontmatter = match serde_yaml::from_str(frontmatter) {
                Ok(fm) => fm,
                Err(e) => {
                    tracing::warn!(
                        "skill {} frontmatter invalid ({e}); skipped",
                        skill_md.display()
                    );
                    continue;
                }
            };
            if fm.name.is_empty() {
                continue;
            }
            index.skills.insert(
                fm.name.clone(),
                SkillEntry {
                    name: fm.name,
                    description: fm.description,
                    dir: skill_dir,
                },
            );
        }
        Ok(index)
    }

    /// `name → description` pairs, sorted by name.
    pub fn entries(&self) -> impl Iterator<Item = (&String, &SkillEntry)> {
        self.skills.iter()
    }

    pub fn get(&self, name: &str) -> Option<&SkillEntry> {
        self.skills.get(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.skills.keys().map(String::as_str).collect()
    }

    /// Body of a skill (frontmatter stripped), for `load_skill`.
    pub fn body(&self, name: &str) -> Option<String> {
        let entry = self.get(name)?;
        let content = std::fs::read_to_string(entry.dir.join("SKILL.md")).ok()?;
        let (_, body) = split_frontmatter(&content)?;
        Some(body.to_string())
    }
}

/// Split `---\n...\n---\n` frontmatter from the body.
pub(crate) fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---")?;
    let after_newline = rest.strip_prefix('\n').unwrap_or(rest);
    let end = after_newline.find("\n---")?;
    let frontmatter = &after_newline[..end];
    let body_start = end + 4;
    let body = &after_newline[body_start..];
    Some((frontmatter, body))
}

/// `load_skill(name)` tool (spec §5.5).
#[derive(Debug, Clone)]
pub struct LoadSkillTool {
    spec: ToolSpec,
}

impl LoadSkillTool {
    pub fn new() -> Self {
        let spec = ToolSpec {
            name: "load_skill".to_string(),
            description: "Load the full body of an Agent Skill by name. Use when a listed skill is relevant to the task; do not use for skills you already have loaded.".to_string(),
            input_schema: schema_object(
                serde_json::json!({
                    "name": {"type": "string", "description": "Skill name from the skills index"}
                }),
                &["name"],
            ),
            annotations: crate::tools::spec::ToolAnnotations::read_only(),
            kind: crate::tools::spec::ToolKind::Local,
            timeout: std::time::Duration::from_secs(30),
            max_output_tokens: 10_000,
        };
        Self { spec }
    }
}

impl Default for LoadSkillTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for LoadSkillTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let name = args["name"]
            .as_str()
            .ok_or_else(|| ToolError::Recoverable("name is required".into()))?;
        match ctx.skills.body(name) {
            Some(body) => Ok(ToolOutput::new(body)),
            None => Err(ToolError::Recoverable(format!(
                "unknown skill `{name}`. Available skills: {}",
                ctx.skills.names().join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_frontmatter_and_body() {
        let content = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\nBody text.\n";
        let (fm, body) = split_frontmatter(content).unwrap();
        assert!(fm.contains("name: foo"));
        assert!(body.contains("# Foo"));
        assert!(body.contains("Body text."));
    }

    #[test]
    fn indexes_skill_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("example");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: example\ndescription: an example skill\n---\n# Example\nbody\n",
        )
        .unwrap();
        let index = SkillsIndex::load(tmp.path()).unwrap();
        let names = index.names();
        assert_eq!(names, vec!["example"]);
        assert_eq!(
            index.get("example").unwrap().description,
            "an example skill"
        );
        assert_eq!(index.body("example").unwrap().trim(), "# Example\nbody");
    }
}
