use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Text, ToolName};

/// The definition of a tool exposed to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Name the model uses to call the tool.
    pub name: ToolName,
    /// Human-readable description of what the tool does.
    pub description: Text,
    /// JSON Schema describing the tool's input object.
    pub input_schema: Value,
}
