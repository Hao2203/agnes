use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use glob::Pattern;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use crate::{Tool, ToolAccess, ToolError, Workspace};

/// Largest number of matching lines the tool will return.
pub const MAX_MATCHES: usize = 200;

/// Largest file the tool will scan, in bytes.
pub const MAX_FILE_BYTES: u64 = 1_000_000;

/// Longest matching line included in the output, in bytes.
pub const MAX_LINE_BYTES: usize = 500;

const SKIPPED_DIRECTORIES: [&str; 4] = [".git", ".jj", "node_modules", "target"];

/// Searches file contents with a regular expression.
///
/// The walk skips `.git`, `.jj`, `node_modules`, and `target`, ignores
/// non-UTF-8 and oversized files, and never leaves the workspace.
#[derive(Debug, Clone)]
pub struct Grep {
    workspace: Workspace,
}

impl Grep {
    /// Creates a search tool confined to `workspace`.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Debug, Deserialize)]
struct GrepInput {
    pattern: String,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "Grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents with a regular expression. Returns `path:line: text` matches."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Rust `regex` pattern"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search from; defaults to the workspace root"
                },
                "include": {
                    "type": "string",
                    "description": "Glob matched against file names, for example `*.rs`"
                },
                "ignore_case": {
                    "type": "boolean",
                    "description": "Match case-insensitively"
                }
            },
            "required": ["pattern"]
        })
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let request: GrepInput =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        if request.pattern.is_empty() {
            return Err(ToolError::InvalidInput {
                message: Text::from("pattern must not be empty"),
            });
        }
        let base = match &request.path {
            Some(path) => self.workspace.resolve_read(path)?,
            None => self.workspace.root().to_path_buf(),
        };
        if !base.is_dir() {
            return Err(ToolError::InvalidInput {
                message: Text::from(format!("{} is not a directory", base.display())),
            });
        }
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || collect(&workspace, &base, &request))
            .await
            .map_err(|error| ToolError::InvalidInput {
                message: Text::from(format!("grep search failed: {error}")),
            })?
    }
}

fn collect(workspace: &Workspace, base: &Path, request: &GrepInput) -> Result<Text, ToolError> {
    let regex = build_regex(request)?;
    let include = request
        .include
        .as_deref()
        .map(Pattern::new)
        .transpose()
        .map_err(|error| ToolError::InvalidInput {
            message: Text::from(format!("invalid include pattern: {error}")),
        })?;

    let walker = WalkDir::new(base)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !(entry.depth() > 0
                && entry.file_type().is_dir()
                && SKIPPED_DIRECTORIES.contains(&name.as_ref()))
        });

    let mut matches = Vec::new();
    let mut truncated = false;
    'walk: for entry in walker {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let excluded = include
            .as_ref()
            .is_some_and(|include| !include.matches(entry.file_name().to_string_lossy().as_ref()));
        if excluded {
            continue;
        }
        let Ok(resolved) = entry.path().canonicalize() else {
            continue;
        };
        if !workspace.is_within(&resolved) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&resolved) else {
            continue;
        };
        let path = workspace.relativize(&resolved);
        for (index, line) in content.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            matches.push(format!("{}:{}: {}", path.display(), index + 1, clip(line)));
            if matches.len() == MAX_MATCHES {
                truncated = true;
                break 'walk;
            }
        }
    }

    if matches.is_empty() {
        return Ok(Text::from("no matches"));
    }
    let mut output = matches.join("\n");
    if truncated {
        let _ = write!(output, "\n… (truncated after {MAX_MATCHES} matches)");
    }
    Ok(Text::from(output))
}

fn build_regex(request: &GrepInput) -> Result<Regex, ToolError> {
    RegexBuilder::new(&request.pattern)
        .case_insensitive(request.ignore_case)
        .build()
        .map_err(|error| ToolError::InvalidInput {
            message: Text::from(format!("invalid regex `{}`: {error}", request.pattern)),
        })
}

fn clip(line: &str) -> &str {
    if line.len() <= MAX_LINE_BYTES {
        return line;
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

#[cfg(test)]
mod tests {
    use agnes_runtime::RequestContext;
    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, ToolError, Workspace};

    use super::Grep;

    fn grepper(root: &TempDir) -> Grep {
        Grep::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn reports_path_line_and_text() {
        let root = TempDir::new("grep");
        root.write("src/lib.rs", "fn main() {}\nlet value = 1;\n");
        let output = grepper(&root)
            .call(&RequestContext::new(), json!({"pattern": "value"}))
            .await
            .unwrap();
        assert_eq!(output.as_str(), "src/lib.rs:2: let value = 1;");
    }

    #[tokio::test]
    async fn filters_with_include() {
        let root = TempDir::new("grep-include");
        root.write("src/a.rs", "needle\n");
        root.write("src/b.txt", "needle\n");
        let output = grepper(&root)
            .call(
                &RequestContext::new(),
                json!({"pattern": "needle", "include": "*.rs"}),
            )
            .await
            .unwrap();
        assert_eq!(output.as_str(), "src/a.rs:1: needle");
    }

    #[tokio::test]
    async fn supports_case_insensitive_searches() {
        let root = TempDir::new("grep-case");
        root.write("a.txt", "Needle\n");
        let output = grepper(&root)
            .call(
                &RequestContext::new(),
                json!({"pattern": "needle", "ignore_case": true}),
            )
            .await
            .unwrap();
        assert_eq!(output.as_str(), "a.txt:1: Needle");
    }

    #[tokio::test]
    async fn skips_generated_directories() {
        let root = TempDir::new("grep-skip");
        root.write("target/generated.rs", "needle\n");
        root.write("src/real.rs", "needle\n");
        let output = grepper(&root)
            .call(&RequestContext::new(), json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(output.as_str(), "src/real.rs:1: needle");
    }

    #[tokio::test]
    async fn rejects_a_search_outside_the_workspace() {
        let root = TempDir::new("grep-jail");
        let error = grepper(&root)
            .call(
                &RequestContext::new(),
                json!({"pattern": "x", "path": ".."}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::PathOutsideWorkspace { .. }));
    }

    #[tokio::test]
    async fn rejects_an_invalid_regex() {
        let root = TempDir::new("grep-invalid");
        let error = grepper(&root)
            .call(&RequestContext::new(), json!({"pattern": "("}))
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidInput { .. }));
    }
}
