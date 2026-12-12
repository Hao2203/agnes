use agnes_message::Text;
use agnes_runtime::RequestContext;
use async_trait::async_trait;
use serde_json::Value;

use crate::{ToolError, ToolPreview};

/// The side-effect level a tool declares.
///
/// The level does not itself grant or require approval; the host's
/// [`ApprovalPolicy`](crate::ApprovalPolicy) decides. The default policy,
/// [`DenyWrites`](crate::DenyWrites), allows read-only tools and denies the
/// rest.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccess {
    /// The tool observes state without changing it.
    ReadOnly,
    /// The tool may change files, processes, or remote state.
    Mutating,
}

/// A capability the model can invoke.
///
/// Implementations describe themselves with a name, a description, and a JSON
/// Schema for their input object. The name is validated when the tool is added
/// to a [`ToolRegistry`](crate::ToolRegistry).
///
/// Every call carries the request's [`RequestContext`], which holds tracing,
/// deadlines, cancellation, and host-defined resources such as database pools.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The name the model uses to call this tool.
    ///
    /// Runtime-generated tools may return a name stored in `self`; built-ins
    /// return string literals.
    fn name(&self) -> &str;

    /// A short description shown to the model and to approval prompts.
    fn description(&self) -> &str;

    /// JSON Schema for the tool's input object.
    fn input_schema(&self) -> Value;

    /// The tool's side-effect level.
    ///
    /// Defaults to [`ToolAccess::Mutating`], so a new tool is never
    /// accidentally treated as safe.
    fn access(&self) -> ToolAccess {
        ToolAccess::Mutating
    }

    /// Describes what the call would do.
    ///
    /// The registry calls this during authorization, so an implementation may
    /// read the target file to build a diff. Returning `None` leaves the
    /// approver with the raw input. A preview must not have side effects.
    async fn preview(
        &self,
        _context: &RequestContext,
        _input: &Value,
    ) -> Option<ToolPreview> {
        None
    }

    /// Runs the tool.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the input is unusable or the work fails. The
    /// turn engine reports the error back to the model instead of aborting.
    async fn call(&self, context: &RequestContext, input: Value) -> Result<Text, ToolError>;
}
