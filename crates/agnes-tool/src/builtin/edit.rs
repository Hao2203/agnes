use std::path::{Path, PathBuf};

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::write::MAX_WRITE_BYTES;
use crate::{Tool, ToolError, ToolPreview, Workspace};

/// Replaces an exact string in a UTF-8 text file.
///
/// By default `old_string` must occur exactly once, which prevents an
/// ambiguous edit from changing the wrong place. Set `replace_all` to change
/// every occurrence.
#[derive(Debug, Clone)]
pub struct Edit {
    workspace: Workspace,
}

impl Edit {
    /// Creates an editor confined to `workspace`.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }

    async fn plan(&self, input: &EditInput) -> Result<(PathBuf, String, String), ToolError> {
        if input.old_string.is_empty() {
            return Err(ToolError::InvalidInput {
                message: Text::from("old_string must not be empty"),
            });
        }
        let resolved = self.workspace.resolve_write(&input.path)?;
        let before = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|error| io_error(&input.path, error))?;
        let matches = before.matches(&input.old_string).count();
        if matches == 0 {
            return Err(ToolError::InvalidInput {
                message: Text::from(format!(
                    "old_string was not found in {}",
                    input.path.display()
                )),
            });
        }
        if matches > 1 && !input.replace_all {
            return Err(ToolError::InvalidInput {
                message: Text::from(format!(
                    "old_string matches {matches} times in {}; add surrounding context or set replace_all",
                    input.path.display()
                )),
            });
        }
        let after = if input.replace_all {
            before.replace(&input.old_string, &input.new_string)
        } else {
            before.replacen(&input.old_string, &input.new_string, 1)
        };
        if after.len() > MAX_WRITE_BYTES {
            return Err(ToolError::TooLarge {
                path: Text::from(input.path.display().to_string()),
                limit: MAX_WRITE_BYTES,
            });
        }
        Ok((resolved, before, after))
    }
}

#[derive(Deserialize)]
struct EditInput {
    path: PathBuf,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for Edit {
    fn name(&self) -> &'static str {
        "Edit"
    }

    fn description(&self) -> &'static str {
        "Replace an exact string in a UTF-8 text file. `old_string` must be unique unless `replace_all` is true."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path of the file to edit, relative to the workspace"
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace; must not be empty"
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence instead of requiring a unique match"
                }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    async fn preview(&self, _context: &RequestContext, input: &Value) -> Option<ToolPreview> {
        let request: EditInput = serde_json::from_value(input.clone()).ok()?;
        let (path, before, after) = self.plan(&request).await.ok()?;
        Some(ToolPreview::diff(path, &before, &after))
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let request: EditInput =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        let (resolved, _, after) = self.plan(&request).await?;
        tokio::fs::write(&resolved, after.as_bytes())
            .await
            .map_err(|error| io_error(&request.path, error))?;
        Ok(Text::from(format!("edited {}", request.path.display())))
    }
}

fn io_error(path: &Path, error: std::io::Error) -> ToolError {
    ToolError::Io {
        path: Text::from(path.display().to_string()),
        source: error,
    }
}

#[cfg(test)]
mod tests {
    use agnes_runtime::RequestContext;
    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, ToolError, ToolPreview, Workspace};

    use super::Edit;

    fn editor(root: &TempDir) -> Edit {
        Edit::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn replaces_a_unique_string() {
        let root = TempDir::new("edit");
        root.write("lib.rs", "let a = 1;\nlet b = 2;\n");
        editor(&root)
            .call(
                &RequestContext::new(),
                json!({"path": "lib.rs", "old_string": "let b = 2;", "new_string": "let b = 3;"}),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("lib.rs")).unwrap(),
            "let a = 1;\nlet b = 3;\n"
        );
    }

    #[tokio::test]
    async fn rejects_an_ambiguous_edit() {
        let root = TempDir::new("edit-ambiguous");
        root.write("lib.rs", "x\nx\n");
        let error = editor(&root)
            .call(
                &RequestContext::new(),
                json!({"path": "lib.rs", "old_string": "x", "new_string": "y"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidInput { .. }));
    }

    #[tokio::test]
    async fn replaces_every_occurrence_on_request() {
        let root = TempDir::new("edit-all");
        root.write("lib.rs", "x\nx\n");
        editor(&root)
            .call(&RequestContext::new(), json!({"path": "lib.rs", "old_string": "x", "new_string": "y", "replace_all": true}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("lib.rs")).unwrap(),
            "y\ny\n"
        );
    }

    #[tokio::test]
    async fn reports_a_missing_match() {
        let root = TempDir::new("edit-missing");
        root.write("lib.rs", "abc\n");
        let error = editor(&root)
            .call(
                &RequestContext::new(),
                json!({"path": "lib.rs", "old_string": "zzz", "new_string": "y"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidInput { .. }));
    }

    #[tokio::test]
    async fn previews_the_edit() {
        let root = TempDir::new("edit-preview");
        root.write("lib.rs", "one\ntwo\n");
        let preview = editor(&root)
            .preview(
                &RequestContext::new(),
                &json!({"path": "lib.rs", "old_string": "two", "new_string": "three"}),
            )
            .await
            .unwrap();
        let ToolPreview::Diff { before, after, .. } = preview else {
            panic!("expected a diff");
        };
        assert_eq!(after.as_str(), "one\nthree\n");
        assert_eq!(before.as_str(), "one\ntwo\n");
    }
}
