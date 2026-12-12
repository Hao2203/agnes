use std::fmt::Write as _;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{Tool, ToolError, ToolPreview, Workspace};

/// Time limit applied when the model does not ask for one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Longest time limit the model may request.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// Largest combined output the tool returns, in bytes.
pub const MAX_OUTPUT_BYTES: usize = 30_000;

/// Runs a shell command in the workspace root.
///
/// The command runs in its own process group; a timeout kills the whole group,
/// not just the shell. Approval is required by default.
#[derive(Debug, Clone)]
pub struct Bash {
    workspace: Workspace,
    timeout: Duration,
}

impl Bash {
    /// Creates a command runner whose working directory is the workspace root.
    ///
    /// The command itself may still reach any path; approval is the gate.
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Sets the default timeout, capped at [`MAX_TIMEOUT`].
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.min(MAX_TIMEOUT);
        self
    }
}

#[derive(Debug, Deserialize)]
struct BashInput {
    command: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[async_trait]
impl Tool for Bash {
    fn name(&self) -> &'static str {
        "Bash"
    }

    fn description(&self) -> &'static str {
        "Run a shell command in the workspace root. Output is capped at 30 KB; the default timeout is 120 seconds."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Command passed to `bash -c`"
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600_000,
                    "description": "Timeout in milliseconds; defaults to 120000"
                }
            },
            "required": ["command"]
        })
    }

    async fn preview(&self, _context: &RequestContext, input: &Value) -> Option<ToolPreview> {
        let request: BashInput = serde_json::from_value(input.clone()).ok()?;
        Some(ToolPreview::text(request.command))
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let BashInput {
            command,
            timeout_ms,
        } = serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
            message: Text::from(error.to_string()),
        })?;
        if command.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: Text::from("command must not be empty"),
            });
        }
        if timeout_ms == Some(0) {
            return Err(ToolError::InvalidInput {
                message: Text::from("timeout_ms must be at least 1"),
            });
        }
        let timeout = timeout_ms.map_or(self.timeout, |milliseconds| {
            Duration::from_millis(milliseconds).min(MAX_TIMEOUT)
        });

        let mut process = std::process::Command::new(shell());
        process
            .arg(shell_flag())
            .arg(&command)
            .current_dir(self.workspace.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A fresh process group lets a timeout kill the shell's children.
            process.process_group(0);
        }
        let mut child = tokio::process::Command::from(process)
            .kill_on_drop(true)
            .spawn()
            .map_err(command_error)?;
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::CommandFailed {
                message: Text::from("could not capture stdout"),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::CommandFailed {
                message: Text::from("could not capture stderr"),
            })?;

        let (out, err, completion) = tokio::join!(
            read_capped(stdout),
            read_capped(stderr),
            wait_for(&mut child, timeout, pid)
        );
        let out = out.map_err(command_error)?;
        let err = err.map_err(command_error)?;
        let output = render(&out, &err);

        match completion? {
            Completion::Exited(status) if status.success() => {
                Ok(Text::from(if output.is_empty() {
                    "(no output)".to_owned()
                } else {
                    output
                }))
            }
            Completion::Exited(status) => Err(ToolError::CommandFailed {
                message: Text::from(format!("exit status {status}\n{output}")),
            }),
            Completion::TimedOut => Err(ToolError::CommandFailed {
                message: Text::from(format!(
                    "timed out after {} ms\n{output}",
                    timeout.as_millis()
                )),
            }),
        }
    }
}

enum Completion {
    Exited(ExitStatus),
    TimedOut,
}

async fn wait_for(
    child: &mut tokio::process::Child,
    timeout: Duration,
    pid: Option<u32>,
) -> Result<Completion, ToolError> {
    if let Ok(status) = tokio::time::timeout(timeout, child.wait()).await {
        Ok(Completion::Exited(status.map_err(command_error)?))
    } else {
        kill_group(pid);
        let _ = child.start_kill();
        child.wait().await.map_err(command_error)?;
        Ok(Completion::TimedOut)
    }
}

async fn read_capped<R>(mut reader: R) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    // One byte over the limit tells us whether the stream was truncated.
    let limit = MAX_OUTPUT_BYTES.saturating_add(1);
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        // Keep draining so the child does not die of SIGPIPE just because we
        // stopped storing its output.
        if buffer.len() < limit {
            let take = read.min(limit - buffer.len());
            buffer.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(buffer)
}

fn render(stdout: &[u8], stderr: &[u8]) -> String {
    let mut output = String::from_utf8_lossy(stdout).into_owned();
    if !stderr.is_empty() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str("[stderr]\n");
        output.push_str(&String::from_utf8_lossy(stderr));
    }
    if output.len() > MAX_OUTPUT_BYTES {
        let mut end = MAX_OUTPUT_BYTES;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        let _ = write!(output, "\n… (output truncated at {MAX_OUTPUT_BYTES} bytes)");
    }
    output
}

fn command_error(error: std::io::Error) -> ToolError {
    ToolError::Io {
        path: Text::from("bash"),
        source: error,
    }
}

#[cfg(unix)]
fn shell() -> &'static str {
    "/bin/bash"
}

#[cfg(not(unix))]
fn shell() -> &'static str {
    "cmd.exe"
}

#[cfg(unix)]
fn shell_flag() -> &'static str {
    "-c"
}

#[cfg(not(unix))]
fn shell_flag() -> &'static str {
    "/C"
}

#[cfg(unix)]
fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    // `process_group(0)` made the child a process-group leader, so its own pid
    // addresses that group. A stale pid merely makes this a no-op.
    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
}

#[cfg(not(unix))]
fn kill_group(_pid: Option<u32>) {}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use agnes_runtime::RequestContext;
    use serde_json::json;

    use crate::test_support::TempDir;
    use crate::{Tool, ToolError, ToolPreview, Workspace};

    use super::{Bash, DEFAULT_TIMEOUT};

    fn bash(root: &TempDir) -> Bash {
        Bash::new(Workspace::new(root.path()).unwrap())
    }

    #[tokio::test]
    async fn runs_in_the_workspace_root() {
        let root = TempDir::new("bash-cwd");
        let output = bash(&root)
            .call(&RequestContext::new(), json!({"command": "pwd"}))
            .await
            .unwrap();
        assert_eq!(
            output.as_str().trim(),
            root.path().canonicalize().unwrap().display().to_string()
        );
    }

    #[tokio::test]
    async fn reports_a_nonzero_exit_with_output() {
        let root = TempDir::new("bash-exit");
        let error = bash(&root)
            .call(
                &RequestContext::new(),
                json!({"command": "echo failed; exit 3"}),
            )
            .await
            .unwrap_err();
        let ToolError::CommandFailed { message } = error else {
            panic!("expected a command failure");
        };
        assert!(message.as_str().contains("exit status"));
        assert!(message.as_str().contains("failed"));
    }

    #[tokio::test]
    async fn a_timeout_kills_the_command() {
        let root = TempDir::new("bash-timeout");
        let tool = bash(&root).with_timeout(Duration::from_millis(100));
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            tool.call(&RequestContext::new(), json!({"command": "sleep 10"})),
        )
        .await
        .expect("the tool should return after its timeout")
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(error, ToolError::CommandFailed { .. }));
    }

    #[tokio::test]
    async fn caps_large_output() {
        let root = TempDir::new("bash-cap");
        let output = bash(&root)
            .call(&RequestContext::new(), json!({"command": "seq 1 100000"}))
            .await
            .unwrap();
        assert!(output.as_str().len() <= super::MAX_OUTPUT_BYTES + 100);
        assert!(output.as_str().contains("output truncated"));
    }

    #[tokio::test]
    async fn previews_the_command() {
        let root = TempDir::new("bash-preview");
        let preview = bash(&root)
            .preview(&RequestContext::new(), &json!({"command": "cargo test"}))
            .await
            .unwrap();
        assert_eq!(preview, ToolPreview::text("cargo test"));
    }

    #[test]
    fn the_default_timeout_is_two_minutes() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(120));
    }
}
