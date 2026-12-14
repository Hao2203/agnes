//! The interactive permission gate.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

use agnes_agent::{
    Approval, ApprovalPolicy, ApprovalRequest, RequestContext, Text, ToolAccess, ToolPreview,
};
use async_trait::async_trait;

use crate::config::PermissionMode;
use crate::keys::StdinGate;

/// Whether the host can ask the user a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prompting {
    /// Ask on the terminal; stdin is live.
    Interactive,
    /// Never ask; deny tools that need approval.
    Headless,
}

/// Applies the CLI permission mode, prompting when the mode requires it.
///
/// The policy decides by the tool's declared [`ToolAccess`], so a mutating
/// tool is covered even when its name is not one of the built-ins.
#[derive(Debug)]
pub(crate) struct CliApprovalPolicy {
    mode: PermissionMode,
    prompting: Prompting,
    allowed: Mutex<HashSet<String>>,
    stdin: Arc<StdinGate>,
}

impl CliApprovalPolicy {
    pub(crate) fn new(
        mode: PermissionMode,
        prompting: Prompting,
        allowed: impl IntoIterator<Item = String>,
        stdin: Arc<StdinGate>,
    ) -> Self {
        Self {
            mode,
            prompting,
            allowed: Mutex::new(allowed.into_iter().collect()),
            stdin,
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
impl ApprovalPolicy for CliApprovalPolicy {
    async fn decide(&self, _context: &RequestContext, request: ApprovalRequest<'_>) -> Approval {
        let tool = request.tool;
        match self.mode {
            PermissionMode::Danger => return Approval::Allow,
            PermissionMode::Plan | PermissionMode::ReadOnly => {
                return match request.access {
                    ToolAccess::ReadOnly => Approval::Allow,
                    _ => Approval::Deny(Text::from(format!(
                        "`{tool}` is disabled in {} mode",
                        self.mode.label()
                    ))),
                };
            }
            PermissionMode::WorkspaceWrite => {}
        }
        // The path jail confines the file tools; the mode trusts it.
        if request.access == ToolAccess::ReadOnly
            || matches!(tool, "Write" | "Edit")
            || self.is_allowed(tool)
        {
            return Approval::Allow;
        }
        if self.prompting == Prompting::Headless {
            return Approval::Deny(Text::from(format!(
                "`{tool}` requires approval; run interactively, pass --allow-tool {tool}, or use --permission-mode danger"
            )));
        }

        let prompt = render_request(&request);
        // The turn's Esc reader is also on stdin; the gate pauses it and
        // restores line editing for the duration of the question.
        let stdin = Arc::clone(&self.stdin);
        let decision = match tokio::task::spawn_blocking(move || {
            stdin.prompt(|| prompt_user(&prompt))
        })
        .await
        {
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
    let access = match request.access {
        ToolAccess::ReadOnly => "read-only",
        _ => "mutating",
    };
    let mut output = format!(
        "tool: {} ({access})\ndescription: {}\n",
        request.tool, request.description
    );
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
    use agnes_agent::{
        Approval, ApprovalPolicy, ApprovalRequest, RequestContext, ToolAccess, ToolPreview,
    };
    use serde_json::json;

    use crate::config::PermissionMode;

    use std::sync::Arc;

    use crate::keys::StdinGate;

    use super::{CliApprovalPolicy, Prompting, render_request};

    fn gate() -> Arc<StdinGate> {
        Arc::new(StdinGate::new())
    }

    fn request<'a>(
        tool: &'a str,
        description: &'a str,
        access: ToolAccess,
        input: &'a serde_json::Value,
    ) -> ApprovalRequest<'a> {
        ApprovalRequest::new(tool, description, access, input, None)
    }

    #[tokio::test]
    async fn plan_mode_allows_read_only_tools() {
        let policy =
            CliApprovalPolicy::new(PermissionMode::Plan, Prompting::Interactive, [], gate());
        let input = json!({"path": "src/lib.rs"});
        let request = request("Read", "read a file", ToolAccess::ReadOnly, &input);
        assert_eq!(
            policy.decide(&RequestContext::new(), request).await,
            Approval::Allow
        );
    }

    #[tokio::test]
    async fn plan_mode_denies_mutations() {
        let policy =
            CliApprovalPolicy::new(PermissionMode::Plan, Prompting::Interactive, [], gate());
        let input = json!({"command": "rm -rf target"});
        let request = request("Bash", "run a command", ToolAccess::Mutating, &input);
        assert!(matches!(
            policy.decide(&RequestContext::new(), request).await,
            Approval::Deny(_)
        ));
    }

    #[test]
    fn rendering_includes_the_description_and_access() {
        let input = json!({});
        let request = request("Edit", "edit a file", ToolAccess::Mutating, &input);
        let rendered = render_request(&request);
        assert!(rendered.contains("tool: Edit (mutating)"));
        assert!(rendered.contains("description: edit a file"));
    }

    #[tokio::test]
    async fn danger_allows_everything() {
        let policy =
            CliApprovalPolicy::new(PermissionMode::Danger, Prompting::Headless, [], gate());
        let input = json!({"command": "rm -rf target"});
        assert_eq!(
            policy
                .decide(
                    &RequestContext::new(),
                    request("Bash", "run a command", ToolAccess::Mutating, &input),
                )
                .await,
            Approval::Allow
        );
    }

    #[tokio::test]
    async fn workspace_write_trusts_file_tools() {
        let policy = CliApprovalPolicy::new(
            PermissionMode::WorkspaceWrite,
            Prompting::Headless,
            [],
            gate(),
        );
        let input = json!({"path": "src/lib.rs", "content": "x"});
        assert_eq!(
            policy
                .decide(
                    &RequestContext::new(),
                    request("Write", "write a file", ToolAccess::Mutating, &input),
                )
                .await,
            Approval::Allow
        );
    }

    #[tokio::test]
    async fn workspace_write_denies_bash_without_a_prompt() {
        let policy = CliApprovalPolicy::new(
            PermissionMode::WorkspaceWrite,
            Prompting::Headless,
            [],
            gate(),
        );
        let input = json!({"command": "cargo test"});
        assert!(matches!(
            policy
                .decide(
                    &RequestContext::new(),
                    request("Bash", "run a command", ToolAccess::Mutating, &input),
                )
                .await,
            Approval::Deny(_)
        ));
    }

    #[tokio::test]
    async fn preapproved_tools_skip_the_prompt() {
        let policy = CliApprovalPolicy::new(
            PermissionMode::WorkspaceWrite,
            Prompting::Headless,
            ["Bash".to_owned()],
            gate(),
        );
        let input = json!({"command": "cargo test"});
        assert_eq!(
            policy
                .decide(
                    &RequestContext::new(),
                    request("Bash", "run a command", ToolAccess::Mutating, &input),
                )
                .await,
            Approval::Allow
        );
    }

    #[test]
    fn request_rendering_shows_the_diff() {
        let input = json!({});
        let preview = ToolPreview::diff("src/lib.rs", "old", "new");
        let request = ApprovalRequest::new(
            "Edit",
            "edit a file",
            ToolAccess::Mutating,
            &input,
            Some(&preview),
        );
        let rendered = render_request(&request);
        assert!(rendered.contains("tool: Edit (mutating)"));
        assert!(rendered.contains("--- before ---\nold"));
        assert!(rendered.contains("--- after ---\nnew"));
    }
}
