//! Asking a host whether a tool call may run.

use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde_json::Value;

use crate::{ToolAccess, ToolPreview};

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
    /// approving host owns any session cache. A policy that caches can return
    /// `Allow` on later calls.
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
    /// The tool's own description, for human-readable approval prompts.
    pub description: &'a str,
    /// Whether the tool is read-only or mutating.
    pub access: ToolAccess,
    /// Arguments supplied by the model.
    pub input: &'a Value,
    /// What the tool says it would do, when it can say.
    pub preview: Option<&'a ToolPreview>,
}

impl<'a> ApprovalRequest<'a> {
    /// Builds a request for one call.
    #[must_use]
    pub const fn new(
        tool: &'a str,
        description: &'a str,
        access: ToolAccess,
        input: &'a Value,
        preview: Option<&'a ToolPreview>,
    ) -> Self {
        Self {
            tool,
            description,
            access,
            input,
            preview,
        }
    }
}

/// Decides whether a tool call may run.
///
/// The registry calls this for every tool, including read-only ones, so a
/// policy that wants plan/read-only semantics must allow
/// [`ToolAccess::ReadOnly`]. A denial becomes an error tool result; it does
/// not abort the turn.
#[async_trait]
pub trait ApprovalPolicy: Send + Sync {
    /// Returns the decision for `request`.
    async fn decide(
        &self,
        context: &RequestContext,
        request: ApprovalRequest<'_>,
    ) -> Approval;
}

/// The default policy: allow read-only tools, deny everything else.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyWrites;

#[async_trait]
impl ApprovalPolicy for DenyWrites {
    async fn decide(
        &self,
        _context: &RequestContext,
        request: ApprovalRequest<'_>,
    ) -> Approval {
        match request.access {
            ToolAccess::ReadOnly => Approval::Allow,
            _ => Approval::Deny(Text::from(format!(
                "`{}` is not allowed by the default policy",
                request.tool
            ))),
        }
    }
}

/// Approves every call.
///
/// Use for trusted, non-interactive runs; it bypasses the approval gate
/// entirely.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

#[async_trait]
impl ApprovalPolicy for AllowAll {
    async fn decide(
        &self,
        _context: &RequestContext,
        _request: ApprovalRequest<'_>,
    ) -> Approval {
        Approval::Allow
    }
}

/// Denies every call that reaches it.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

#[async_trait]
impl ApprovalPolicy for DenyAll {
    async fn decide(
        &self,
        _context: &RequestContext,
        _request: ApprovalRequest<'_>,
    ) -> Approval {
        Approval::Deny(Text::from("approval is disabled"))
    }
}
