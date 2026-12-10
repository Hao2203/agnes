//! The interactive permission gate.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Mutex;

use agnes_agent::{Approval, ApprovalRequest, Approver, Text, ToolPreview};
use async_trait::async_trait;

use crate::config::PermissionMode;

/// Whether the host can ask the user a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prompting {
    /// Ask on the terminal; stdin is live.
    Interactive,
    /// Never ask; deny tools that need approval.
    Headless,
}

/// Applies the CLI permission mode, prompting when the mode requires it.
#[derive(Debug)]
pub(crate) struct CliApprover {
    mode: PermissionMode,
    prompting: Prompting,
    allowed: Mutex<HashSet<String>>,
}

impl CliApprover {
    pub(crate) fn new(
        mode: PermissionMode,
        prompting: Prompting,
        allowed: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            mode,
            prompting,
            allowed: Mutex::new(allowed.into_iter().collect()),
        }
    }

    fn is_allowed(&self, tool: &str) -> bool {
        self.allowed
            .lock()
            .expect("the approval cache is not poisoned")
            .contains(tool)
    }

    fn remember(&self, tool: &str) {
        self.allowed
            .lock()
            .expect("the approval cache is not poisoned")
            .insert(tool.to_owned());
    }
}

#[async_trait]
impl Approver for CliApprover {
    async fn approve(&self, request: ApprovalRequest<'_>) -> Approval {
        let tool = request.tool;
        match self.mode {
            PermissionMode::Danger => return Approval::Allow,
            PermissionMode::Plan | PermissionMode::ReadOnly => {
                return Approval::Deny(Text::from(format!(
                    "`{tool}` is disabled in {} mode",
                    self.mode.label()
                )));
            }
            PermissionMode::WorkspaceWrite => {}
        }
        // The path jail confines these tools; the mode trusts it.
        if matches!(tool, "Write" | "Edit") || self.is_allowed(tool) {
            return Approval::Allow;
        }
        if self.prompting == Prompting::Headless {
            return Approval::Deny(Text::from(format!(
                "`{tool}` requires approval; run interactively, pass --allow-tool {tool}, or use --permission-mode danger"
            )));
        }

        let prompt = render_request(&request);
        let decision = match tokio::task::spawn_blocking(move || prompt_user(&prompt)).await {
            Ok(decision) => decision,
            Err(error) => {
                return Approval::Deny(Text::from(format!("approval prompt failed: {error}")));
            }
        };
        match decision {
            Decision::Once => Approval::Allow,
            Decision::Session => {
                self.remember(tool);
                Approval::AllowForSession
            }
            Decision::Deny => Approval::Deny(Text::from("the user denied this call")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Once,
    Session,
    Deny,
}

fn prompt_user(prompt: &str) -> Decision {
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "{prompt}");
    let _ = write!(stderr, "Allow? [y] once / [s] session / [n] deny: ");
    let _ = stderr.flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return Decision::Deny;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Decision::Once,
        "s" | "session" => Decision::Session,
        _ => Decision::Deny,
    }
}

fn render_request(request: &ApprovalRequest<'_>) -> String {
    let mut output = format!("tool: {}\n", request.tool);
    match request.preview {
        Some(ToolPreview::Text { text }) => {
            output.push_str(text.as_str());
            output.push('\n');
        }
        Some(ToolPreview::Diff {
            path,
            before,
            after,
        }) => {
            let _ = write!(
                output,
                "file: {}\n--- before ---\n{}\n--- after ---\n{}\n",
                path.display(),
                before.as_str(),
                after.as_str()
            );
        }
        Some(_) => {}
        None => {
            if let Ok(input) = serde_json::to_string_pretty(request.input) {
                output.push_str(&input);
                output.push('\n');
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use agnes_agent::{Approval, ApprovalRequest, Approver, ToolPreview};
    use serde_json::json;

    use crate::config::PermissionMode;

    use super::{CliApprover, Prompting, render_request};

    fn request<'a>(tool: &'a str, input: &'a serde_json::Value) -> ApprovalRequest<'a> {
        ApprovalRequest::new(tool, input, None)
    }

    #[tokio::test]
    async fn danger_allows_everything() {
        let approver = CliApprover::new(PermissionMode::Danger, Prompting::Headless, []);
        let input = json!({"command": "rm -rf target"});
        assert_eq!(
            approver.approve(request("Bash", &input)).await,
            Approval::Allow
        );
    }

    #[tokio::test]
    async fn plan_denies_mutations() {
        let approver = CliApprover::new(PermissionMode::Plan, Prompting::Interactive, []);
        let input = json!({"command": "touch x"});
        assert!(matches!(
            approver.approve(request("Bash", &input)).await,
            Approval::Deny(_)
        ));
    }

    #[tokio::test]
    async fn workspace_write_trusts_file_tools() {
        let approver = CliApprover::new(PermissionMode::WorkspaceWrite, Prompting::Headless, []);
        let input = json!({"path": "src/lib.rs", "content": "x"});
        assert_eq!(
            approver.approve(request("Write", &input)).await,
            Approval::Allow
        );
    }

    #[tokio::test]
    async fn workspace_write_denies_bash_without_a_prompt() {
        let approver = CliApprover::new(PermissionMode::WorkspaceWrite, Prompting::Headless, []);
        let input = json!({"command": "cargo test"});
        assert!(matches!(
            approver.approve(request("Bash", &input)).await,
            Approval::Deny(_)
        ));
    }

    #[tokio::test]
    async fn preapproved_tools_skip_the_prompt() {
        let approver = CliApprover::new(
            PermissionMode::WorkspaceWrite,
            Prompting::Headless,
            ["Bash".to_owned()],
        );
        let input = json!({"command": "cargo test"});
        assert_eq!(
            approver.approve(request("Bash", &input)).await,
            Approval::Allow
        );
    }

    #[test]
    fn request_rendering_shows_the_diff() {
        let input = json!({});
        let preview = ToolPreview::diff("src/lib.rs", "old", "new");
        let request = ApprovalRequest::new("Edit", &input, Some(&preview));
        let rendered = render_request(&request);
        assert!(rendered.contains("tool: Edit"));
        assert!(rendered.contains("--- before ---\nold"));
        assert!(rendered.contains("--- after ---\nnew"));
    }
}
