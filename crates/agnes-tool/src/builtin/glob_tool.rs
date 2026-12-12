use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolAccess, ToolError, Workspace};

/// Largest number of paths the tool will return.
pub const MAX_RESULTS: usize = 1_000;

/// Finds files by glob pattern.
///
/// The pattern is matched against `path` when given, otherwise against the
/// workspace root. Matches outside the workspace are discarded.
#[derive(Debug, Clone)]
pub struct Glob {
    workspace: Workspace,
}

impl Glob {
    /// Creates a search tool confined to `workspace`.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
struct GlobInput {
    pattern: String,
    #[serde(default)]
    path: Option<PathBuf>,
}

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &'static str {
        "Glob"
    }

    fn description(&self) -> &'static str {
        "Find files by glob pattern, such as `**/*.rs`. Results are paths relative to the workspace."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern, for example `src/**/*.rs`"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search from; defaults to the workspace root"
                }
            },
            "required": ["pattern"]
        })
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let GlobInput { pattern, path } =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        if pattern.is_empty() {
            return Err(ToolError::InvalidInput {
                message: Text::from("pattern must not be empty"),
            });
        }
        let base = match path {
            Some(path) => self.workspace.resolve_read(&path)?,
            None => self.workspace.root().to_path_buf(),
        };
        if !base.is_dir() {
            return Err(ToolError::InvalidInput {
                message: Text::from(format!("{} is not a directory", base.display())),
            });
        }
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || collect(&workspace, &base, &pattern))
            .await
            .map_err(|error| ToolError::InvalidInput {
                message: Text::from(format!("glob search failed: {error}")),
            })?
    }
}

fn collect(workspace: &Workspace, base: &Path, pattern: &str) -> Result<Text, ToolError> {
    let full = if Path::new(pattern).is_absolute() {
        PathBuf::from(pattern)
    } else {
        base.join(pattern)
    };
    let entries = glob::glob(&full.to_string_lossy()).map_err(|error| ToolError::InvalidInput {
        message: Text::from(format!("invalid glob pattern `{pattern}`: {error}")),
    })?;

    let mut paths = BTreeSet::new();
    let mut truncated = false;
    for entry in entries {
        let Ok(path) = entry else {
            continue;
        };
        let Ok(resolved) = path.canonicalize() else {
            continue;
        };
        if !resolved.is_file() || !workspace.contains(&resolved) {
            continue;
        }
        if paths.len() == MAX_RESULTS {
            truncated = true;
            break;
        }
        paths.insert(workspace.relativize(&resolved).to_path_buf());
    }

    if paths.is_empty() {
        return Ok(Text::from("no files matched"));
    }
    let mut output = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if truncated {
        let _ = write!(output, "\n… (truncated after {MAX_RESULTS} results)");
    }
    Ok(Text::from(output))
}

#[cfg(test)]
mod tests {
    use agnes_runtime::RequestContext;
    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, Workspace};

    use super::Glob;

    fn globber(root: &TempDir) -> Glob {
        Glob::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn finds_files_recursively_in_sorted_order() {
        let root = TempDir::new("glob");
        root.write("src/a.rs", "a");
        root.write("src/more/b.rs", "b");
        root.write("src/notes.txt", "n");
        let output = globber(&root)
            .call(&RequestContext::new(), json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert_eq!(output.as_str(), "src/a.rs\nsrc/more/b.rs");
    }

    #[tokio::test]
    async fn searches_from_a_subdirectory() {
        let root = TempDir::new("glob-base");
        root.write("src/a.rs", "a");
        root.write("tests/b.rs", "b");
        let output = globber(&root)
            .call(
                &RequestContext::new(),
                json!({"pattern": "*.rs", "path": "tests"}),
            )
            .await
            .unwrap();
        assert_eq!(output.as_str(), "tests/b.rs");
    }

    #[tokio::test]
    async fn discards_matches_outside_the_workspace() {
        let root = TempDir::new("glob-jail");
        let outside = root.path().with_extension("outside");
        std::fs::write(&outside, "secret").unwrap();
        let output = globber(&root)
            .call(&RequestContext::new(), json!({"pattern": format!("../{}", outside.file_name().unwrap().to_string_lossy())}))
            .await
            .unwrap();
        assert_eq!(output.as_str(), "no files matched");
        std::fs::remove_file(outside).unwrap();
    }

    #[tokio::test]
    async fn rejects_an_invalid_pattern() {
        let root = TempDir::new("glob-invalid");
        let error = globber(&root)
            .call(&RequestContext::new(), json!({"pattern": "["}))
            .await
            .unwrap_err();
        assert!(matches!(error, crate::ToolError::InvalidInput { .. }));
    }
}
