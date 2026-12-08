use agnes_message::Text;
use async_trait::async_trait;
use serde_json::Value;

use crate::ToolError;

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

    /// Runs the tool.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the input is unusable or the work fails. The
    /// turn engine reports the error back to the model instead of aborting.
    async fn call(&self, input: Value) -> Result<Text, ToolError>;
}
