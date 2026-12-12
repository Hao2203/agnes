use std::path::PathBuf;

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolError, ToolPreview, Workspace};

/// Largest file the tool will write, in bytes.
pub const MAX_WRITE_BYTES: usize = 1_000_000;

/// Writes a UTF-8 text file, creating it or replacing its contents.
///
/// The parent directory must already exist.
#[derive(Debug, Clone)]
pub struct Write {
    workspace: Workspace,
}

impl Write {
    /// Creates a writer confined to `workspace`.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
struct WriteInput {
    path: PathBuf,
    content: String,
}

#[async_trait]
impl Tool for Write {
    fn name(&self) -> &'static str {
        "Write"
    }

    fn description(&self) -> &'static str {
        "Write a UTF-8 text file. The parent directory must already exist."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path of the file to write, relative to the workspace"
                },
                "content": {
                    "type": "string",
                    "description": "Complete new contents of the file"
                }
            },
            "required": ["path", "content"]
        })
    }

    async fn preview(&self, _context: &RequestContext, input: &Value) -> Option<ToolPreview> {
        let request: WriteInput = serde_json::from_value(input.clone()).ok()?;
        let resolved = self.workspace.resolve_write(&request.path).ok()?;
        let before = tokio::fs::read_to_string(&resolved)
            .await
            .unwrap_or_default();
        Some(ToolPreview::diff(resolved, &before, &request.content))
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let WriteInput { path, content } =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        if content.len() > MAX_WRITE_BYTES {
            return Err(ToolError::TooLarge {
                path: Text::from(path.display().to_string()),
                limit: MAX_WRITE_BYTES,
            });
        }
        let resolved = self.workspace.resolve_write(&path)?;
        tokio::fs::write(&resolved, content.as_bytes())
            .await
            .map_err(|error| ToolError::Io {
                path: Text::from(path.display().to_string()),
                source: error,
            })?;
        Ok(Text::from(format!(
            "wrote {} bytes to {}",
            content.len(),
            resolved.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use agnes_runtime::RequestContext;
    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, ToolError, ToolPreview, Workspace};

    use super::{MAX_WRITE_BYTES, Write};

    fn writer(root: &TempDir) -> Write {
        Write::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn creates_and_replaces_files() {
        let root = TempDir::new("write");
        let tool = writer(&root);

        tool.call(
            &RequestContext::new(),
            json!({"path": "notes.txt", "content": "first"}),
        )
        .await
        .unwrap();
        tool.call(
            &RequestContext::new(),
            json!({"path": "notes.txt", "content": "second"}),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(root.path().join("notes.txt")).unwrap(),
            "second"
        );
    }

    #[tokio::test]
    async fn previews_the_previous_and_new_content() {
        let root = TempDir::new("write-preview");
        root.write("notes.txt", "old");
        let preview = writer(&root)
            .preview(
                &RequestContext::new(),
                &json!({"path": "notes.txt", "content": "new"}),
            )
            .await
            .expect("a valid input has a preview");

        let ToolPreview::Diff { before, after, .. } = preview else {
            panic!("expected a diff");
        };
        assert_eq!(before.as_str(), "old");
        assert_eq!(after.as_str(), "new");
    }

    #[tokio::test]
    async fn rejects_content_above_the_limit() {
        let root = TempDir::new("write-large");
        let content = "x".repeat(MAX_WRITE_BYTES + 1);
        let error = writer(&root)
            .call(
                &RequestContext::new(),
                json!({"path": "large.txt", "content": content}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::TooLarge { .. }));
    }

    #[tokio::test]
    async fn rejects_paths_outside_the_workspace() {
        let root = TempDir::new("write-jail");
        let outside = root.path().with_extension("outside");
        let input = json!({"path": format!("../{}", outside.file_name().unwrap().to_string_lossy()), "content": "x"});

        let error = writer(&root)
            .call(&RequestContext::new(), input)
            .await
            .unwrap_err();

        assert!(matches!(error, ToolError::PathOutsideWorkspace { .. }));
    }
}
