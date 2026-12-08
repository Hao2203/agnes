use std::path::PathBuf;

use agnes_message::Text;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolError};

/// Largest file the tool will read, in bytes.
pub const MAX_BYTES: usize = 100_000;

/// Reads a UTF-8 text file, optionally restricted to a line range.
///
/// Input fields:
///
/// - `path` (required): file to read
/// - `offset` (optional, 1-based first line): defaults to line 1
/// - `limit` (optional): maximum number of lines to return
#[derive(Debug, Clone, Copy, Default)]
pub struct Read;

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
                    "description": "Path of the file to read"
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

    async fn call(&self, input: Value) -> Result<Text, ToolError> {
        let ReadInput {
            path,
            offset,
            limit,
        } = serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
            message: Text::from(error.to_string()),
        })?;
        let display_path = Text::from(path.display().to_string());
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

        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|error| io_error(&display_path, &error))?;
        if metadata.len() > MAX_BYTES as u64 {
            return Err(ToolError::TooLarge {
                path: display_path,
                limit: MAX_BYTES,
            });
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| io_error(&display_path, &error))?;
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

fn io_error(path: &Text, error: &std::io::Error) -> ToolError {
    ToolError::Io {
        path: path.clone(),
        message: Text::from(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use crate::Tool;

    use super::Read;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_path() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("agnes-read-{}-{id}.txt", std::process::id()))
    }

    #[tokio::test]
    async fn reads_a_line_range() {
        let path = temp_path();
        tokio::fs::write(&path, "alpha\nbeta\ngamma\ndelta\n")
            .await
            .unwrap();
        let input = json!({"path": path.to_str().unwrap(), "offset": 2, "limit": 2});
        let output = Read.call(input).await.unwrap();
        assert_eq!(output.as_str(), "beta\ngamma");
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn reads_the_whole_file_by_default() {
        let path = temp_path();
        tokio::fs::write(&path, "alpha\nbeta\n").await.unwrap();
        let input = json!({"path": path.to_str().unwrap()});
        let output = Read.call(input).await.unwrap();
        assert_eq!(output.as_str(), "alpha\nbeta");
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn reports_missing_files() {
        let input = json!({"path": "/definitely/not/here/agnes.txt"});
        assert!(Read.call(input).await.is_err());
    }

    #[tokio::test]
    async fn rejects_zero_limit() {
        let path = temp_path();
        tokio::fs::write(&path, "alpha\n").await.unwrap();
        let input = json!({"path": path.to_str().unwrap(), "limit": 0});
        assert!(Read.call(input).await.is_err());
        tokio::fs::remove_file(&path).await.unwrap();
    }
}
