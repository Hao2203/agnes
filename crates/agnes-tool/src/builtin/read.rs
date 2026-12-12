use std::path::PathBuf;

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolAccess, ToolError, Workspace};

/// Largest file the tool will read, in bytes.
pub const MAX_BYTES: usize = 100_000;

/// Reads a UTF-8 text file, optionally restricted to a line range.
///
/// Input fields:
///
/// - `path` (required): file to read
/// - `offset` (optional, 1-based first line): defaults to line 1
/// - `limit` (optional): maximum number of lines to return
#[derive(Debug, Clone)]
pub struct Read {
    workspace: Workspace,
}

impl Read {
    /// Creates a reader confined to `workspace`.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
struct ReadInput {
    path: PathBuf,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

#[async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        "Read"
    }

    fn description(&self) -> &'static str {
        "Read a UTF-8 text file. Use `offset` (1-based line) and `limit` to select a range."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path of the file to read, relative to the workspace"
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "First line to return, 1-based"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum number of lines to return"
                }
            },
            "required": ["path"]
        })
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let ReadInput {
            path,
            offset,
            limit,
        } = serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
            message: Text::from(error.to_string()),
        })?;
        let offset = offset.unwrap_or(1);
        if offset == 0 {
            return Err(ToolError::InvalidInput {
                message: Text::from("offset must be at least 1"),
            });
        }
        if limit == Some(0) {
            return Err(ToolError::InvalidInput {
                message: Text::from("limit must be at least 1"),
            });
        }

        let resolved = self.workspace.resolve_read(&path)?;
        let display_path = Text::from(path.display().to_string());
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|error| io_error(&display_path, error))?;
        if metadata.len() > MAX_BYTES as u64 {
            return Err(ToolError::TooLarge {
                path: display_path,
                limit: MAX_BYTES,
            });
        }
        let bytes = tokio::fs::read(&resolved)
            .await
            .map_err(|error| io_error(&display_path, error))?;
        let content = String::from_utf8(bytes).map_err(|error| ToolError::InvalidInput {
            message: Text::from(format!("{display_path} is not valid UTF-8: {error}")),
        })?;

        let mut buffer = String::new();
        let mut returned: u64 = 0;
        for (index, line) in content.lines().enumerate() {
            let line_number = index as u64 + 1;
            if line_number < offset {
                continue;
            }
            if limit.is_some_and(|limit| returned >= limit) {
                break;
            }
            if !buffer.is_empty() {
                buffer.push('\n');
            }
            buffer.push_str(line);
            returned += 1;
        }
        Ok(Text::from(buffer))
    }
}

fn io_error(path: &Text, error: std::io::Error) -> ToolError {
    ToolError::Io {
        path: path.clone(),
        source: error,
    }
}

#[cfg(test)]
mod tests {
    use agnes_runtime::RequestContext;
    #[cfg(unix)]
    use std::path::Path;

    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, ToolError, Workspace};

    use super::Read;

    fn reader(root: &TempDir) -> Read {
        Read::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn reads_a_line_range() {
        let root = TempDir::new("read-range");
        root.write("notes.txt", "alpha\nbeta\ngamma\ndelta\n");
        let input = json!({"path": "notes.txt", "offset": 2, "limit": 2});
        let output = reader(&root)
            .call(&RequestContext::new(), input)
            .await
            .unwrap();
        assert_eq!(output.as_str(), "beta\ngamma");
    }

    #[tokio::test]
    async fn reads_the_whole_file_by_default() {
        let root = TempDir::new("read-all");
        root.write("notes.txt", "alpha\nbeta\n");
        let input = json!({"path": "notes.txt"});
        let output = reader(&root)
            .call(&RequestContext::new(), input)
            .await
            .unwrap();
        assert_eq!(output.as_str(), "alpha\nbeta");
    }

    #[tokio::test]
    async fn reports_missing_files() {
        let root = TempDir::new("read-missing");
        let input = json!({"path": "missing.txt"});
        assert!(
            reader(&root)
                .call(&RequestContext::new(), input)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_zero_limit() {
        let root = TempDir::new("read-zero");
        root.write("notes.txt", "alpha\n");
        let input = json!({"path": "notes.txt", "limit": 0});
        assert!(
            reader(&root)
                .call(&RequestContext::new(), input)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_paths_outside_the_workspace() {
        let root = TempDir::new("read-jail");
        let outside = root.path().with_extension("outside");
        std::fs::write(&outside, "secret").unwrap();
        let input =
            json!({"path": format!("../{}", outside.file_name().unwrap().to_string_lossy())});

        let error = reader(&root)
            .call(&RequestContext::new(), input)
            .await
            .unwrap_err();

        assert!(matches!(error, ToolError::PathOutsideWorkspace { .. }));
        std::fs::remove_file(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolves_symlinks_inside_the_root() {
        let root = TempDir::new("read-symlink");
        let target = root.write("real.txt", "hello");
        std::os::unix::fs::symlink(&target, root.path().join("link.txt")).unwrap();
        let workspace = Workspace::new(root.path()).unwrap();
        let resolved = workspace.resolve_read(Path::new("link.txt")).unwrap();
        assert_eq!(resolved, target.canonicalize().unwrap());
    }
}
