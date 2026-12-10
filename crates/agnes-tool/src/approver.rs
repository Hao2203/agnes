//! Asking a host whether a tool call may run.

use agnes_message::Text;
use async_trait::async_trait;
use serde_json::Value;

use crate::ToolPreview;

/// A host's decision about one tool call.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// Run this call.
    Allow,
    /// Run this call and, if the host chooses, remember the decision for the
    /// rest of the session.
    ///
    /// The turn engine treats this exactly like [`Approval::Allow`]; the
    /// approving host owns any session cache. An approver that caches can
    /// return `Allow` on later calls.
    AllowForSession,
    /// Do not run this call. The reason is sent back to the model.
    Deny(Text),
}

/// One call presented for approval.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct ApprovalRequest<'a> {
    /// Name of the tool.
    pub tool: &'a str,
    /// Arguments supplied by the model.
    pub input: &'a Value,
    /// What the tool says it would do, when it can say.
    pub preview: Option<&'a ToolPreview>,
}

impl<'a> ApprovalRequest<'a> {
    /// Builds a request for one call.
    #[must_use]
    pub const fn new(tool: &'a str, input: &'a Value, preview: Option<&'a ToolPreview>) -> Self {
        Self {
            tool,
            input,
            preview,
        }
    }
}

/// Decides whether a tool call may run.
///
/// The turn engine calls this only for tools whose
/// [`Tool::requires_approval`](crate::Tool::requires_approval) is true. A
/// denial becomes an error tool result; it does not abort the turn.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Returns the decision for `request`.
    async fn approve(&self, request: ApprovalRequest<'_>) -> Approval;
}

/// Approves every call.
///
/// Use for trusted, non-interactive runs; it bypasses the approval gate
/// entirely.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

#[async_trait]
impl Approver for AllowAll {
    async fn approve(&self, _request: ApprovalRequest<'_>) -> Approval {
        Approval::Allow
    }
}

/// Denies every call that reaches it.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

#[async_trait]
impl Approver for DenyAll {
    async fn approve(&self, _request: ApprovalRequest<'_>) -> Approval {
        Approval::Deny(Text::from("approval is disabled"))
    }
}
