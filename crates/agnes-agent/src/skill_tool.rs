//! The model-facing `Skill` tool and system-prompt catalog.
//!
//! This module adapts the provider-agnostic [`SkillSet`] to the agent's tool
//! loop. Keeping the adapter here leaves `agnes-skill` independent of
//! `agnes-tool`.

use agnes_message::Text;
use agnes_runtime::RequestContext;
use agnes_skill::{Skill, SkillName, SkillSet};
use agnes_tool::{Tool, ToolAccess, ToolError};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

/// The tool that loads a named skill's instructions.
pub(crate) struct SkillTool {
    skills: SkillSet,
}

impl SkillTool {
    pub(crate) fn new(skills: SkillSet) -> Self {
        Self { skills }
    }
}

/// Renders the system-prompt catalog, or `None` when no skills are present.
pub(crate) fn catalog(skills: &SkillSet) -> Option<Text> {
    if skills.is_empty() {
        return None;
    }
    let mut listing = String::from(
        "# Skills\n\nWhen a task matches one of these skills, call the `Skill` tool with its name to load the full instructions.",
    );
    for (index, skill) in skills.iter().enumerate() {
        listing.push_str(if index == 0 { "\n\n- " } else { "\n- " });
        listing.push_str(skill.name().as_str());
        listing.push_str(": ");
        push_single_line(&mut listing, skill.description());
    }
    Some(Text::from(listing))
}

fn push_single_line(output: &mut String, value: &str) {
    for (index, word) in value.split_whitespace().enumerate() {
        if index > 0 {
            output.push(' ');
        }
        output.push_str(word);
    }
}

#[derive(Deserialize)]
struct Input {
    name: String,
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &'static str {
        "Skill"
    }

    fn description(&self) -> &'static str {
        "Load a skill's full instructions by name."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn input_schema(&self) -> Value {
        let names: Vec<&str> = self
            .skills
            .iter()
            .map(|skill| skill.name().as_str())
            .collect();
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name of the skill to load",
                    "enum": names
                }
            },
            "required": ["name"]
        })
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let Input { name } =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        let name = SkillName::try_from(name).map_err(|error| ToolError::InvalidInput {
            message: Text::from(format!("invalid skill name: {error}")),
        })?;
        let Some(skill) = self.skills.get(&name) else {
            return Err(ToolError::InvalidInput {
                message: Text::from(format!("unknown skill `{name}`")),
            });
        };
        Ok(Text::from(render(skill)))
    }
}

fn render(skill: &Skill) -> String {
    let mut output = format!("Skill loaded: {}", skill.name());
    match skill.root() {
        Some(root) => {
            output.push_str("\nSkill directory: ");
            output.push_str(&root.display().to_string());
            output.push_str(
                "\nSupporting files referenced by these instructions live in that directory; read them with the Read tool using that path.",
            );
        }
        None => output.push_str("\nThis skill has no supporting directory."),
    }
    output.push_str("\n\n");
    output.push_str(skill.body());
    output
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agnes_runtime::RequestContext;
    use agnes_skill::{Skill, SkillSet};
    use agnes_tool::Tool;
    use serde_json::json;

    use super::{SkillTool, catalog};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn skill(name: &str, description: &str) -> Skill {
        Skill::from_markdown(&format!(
            "---\nname: {name}\ndescription: {description}\n---\nBody of {name}."
        ))
        .unwrap()
    }

    fn set(skills: impl IntoIterator<Item = Skill>) -> SkillSet {
        SkillSet::new(skills).unwrap()
    }

    fn tool(skills: SkillSet) -> SkillTool {
        SkillTool::new(skills)
    }

    fn temp_root() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agnes-skill-tool-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn catalog_lists_skills_in_order() {
        let pdf = Skill::from_markdown(
            "---\nname: pdf\ndescription: |\n  Work with\n  PDFs.\n---\nBody.",
        )
        .unwrap();
        let catalog = catalog(&set([skill("code-review", "Review code."), pdf])).unwrap();
        assert_eq!(
            catalog.as_str(),
            "# Skills\n\nWhen a task matches one of these skills, call the `Skill` tool with its name to load the full instructions.\n\n- code-review: Review code.\n- pdf: Work with PDFs."
        );
    }

    #[test]
    fn catalog_is_absent_without_skills() {
        assert!(catalog(&SkillSet::default()).is_none());
    }

    #[test]
    fn schema_enumerates_skill_names() {
        let schema = tool(set([skill("alpha", "A."), skill("beta", "B.")])).input_schema();
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill to load",
                        "enum": ["alpha", "beta"]
                    }
                },
                "required": ["name"]
            })
        );
    }

    #[tokio::test]
    async fn renders_a_skill_without_a_directory() {
        let output = tool(set([skill("demo", "Does things.")]))
            .call(&RequestContext::new(), json!({"name": "demo"}))
            .await
            .unwrap();
        assert_eq!(
            output.as_str(),
            "Skill loaded: demo\nThis skill has no supporting directory.\n\nBody of demo."
        );
    }

    #[tokio::test]
    async fn renders_a_skill_directory() {
        let root = temp_root();
        let directory = root.join("demo");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            "---\ndescription: Does things.\n---\nBody.",
        )
        .unwrap();
        let skill = Skill::open(&directory).unwrap();
        let output = tool(set([skill]))
            .call(&RequestContext::new(), json!({"name": "demo"}))
            .await
            .unwrap();
        let expected_directory = format!(
            "\nSkill directory: {}\nSupporting files referenced by these instructions live in that directory; read them with the Read tool using that path.",
            absolute(&directory).display()
        );
        assert!(output.as_str().contains(&expected_directory));
        assert!(output.as_str().ends_with("Body."));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn rejects_unknown_and_invalid_names() {
        let tool = tool(set([skill("demo", "Does things.")]));
        assert!(
            tool.call(&RequestContext::new(), json!({"name": "missing"}))
                .await
                .is_err()
        );
        assert!(
            tool.call(&RequestContext::new(), json!({"name": "BAD"}))
                .await
                .is_err()
        );
        assert!(tool.call(&RequestContext::new(), json!({})).await.is_err());
    }

    fn absolute(path: &Path) -> PathBuf {
        std::path::absolute(path).unwrap()
    }
}
