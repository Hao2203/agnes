use agnes_message::Text;
use async_trait::async_trait;
use serde_json::Value;

use crate::{ToolError, ToolPreview};

/// A capability the model can invoke.
///
/// Implementations describe themselves with a name, a description, and a JSON
/// Schema for their input object. The name is validated when the tool is added
/// to a [`ToolRegistry`](crate::ToolRegistry).
#[async_trait]
pub trait Tool: Send + Sync {
    /// The name the model uses to call this tool.
    fn name(&self) -> &'static str;

    /// A short description shown to the model.
    fn description(&self) -> &'static str;

    /// JSON Schema for the tool's input object.
    fn input_schema(&self) -> Value;

    /// Whether the tool has no side effects.
    ///
    /// Read-only tools skip the approval gate. The default is `false`, so a
    /// new tool is never accidentally treated as safe.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Whether a host must approve every call.
    ///
    /// Defaults to `!is_read_only()`.
    fn requires_approval(&self) -> bool {
        !self.is_read_only()
    }

    /// Describes what the call would do.
    ///
    /// The turn engine calls this only when approval is required, so an
    /// implementation may read the target file to build a diff. Returning
    /// `None` leaves the approver with the raw input.
    async fn preview(&self, _input: &Value) -> Option<ToolPreview> {
        None
    }

    /// Runs the tool.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the input is unusable or the work fails. The
    /// turn engine reports the error back to the model instead of aborting.
    async fn call(&self, input: Value) -> Result<Text, ToolError>;
}
