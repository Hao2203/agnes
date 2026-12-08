use serde::de::{self, Deserializer};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Text, ToolId, ToolName};

/// A single piece of content inside a [`Message`](crate::Message).
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    /// Plain text.
    Text {
        /// The text payload.
        text: Text,
    },
    /// A request from the model to call a tool.
    ToolUse {
        /// Identifier assigned by the provider.
        id: ToolId,
        /// Name of the tool to call.
        name: ToolName,
        /// Arguments supplied by the model.
        input: Value,
    },
    /// The application's answer to a previous [`ContentBlock::ToolUse`].
    ToolResult {
        /// Identifier of the tool call being answered.
        tool_use_id: ToolId,
        /// Text returned by the tool.
        content: Text,
        /// Whether the tool failed.
        is_error: bool,
    },
    /// A block this crate does not model, preserved verbatim for replay.
    ///
    /// Provider-specific blocks such as `thinking` land here so that a
    /// multi-turn conversation can send them back unchanged.
    Raw(Value),
}

impl Serialize for ContentBlock {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Text { text } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "text")?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            Self::ToolUse { id, name, input } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "tool_use")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("name", name)?;
                map.serialize_entry("input", input)?;
                map.end()
            }
            Self::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let mut map = serializer.serialize_map(Some(3 + usize::from(*is_error)))?;
                map.serialize_entry("type", "tool_result")?;
                map.serialize_entry("tool_use_id", tool_use_id)?;
                map.serialize_entry("content", content)?;
                if *is_error {
                    map.serialize_entry("is_error", &true)?;
                }
                map.end()
            }
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Ok(Self::Raw(value));
        };
        match kind {
            "text" => {
                let text = value.get("text").and_then(Value::as_str).ok_or_else(|| {
                    de::Error::custom("text block is missing a string `text` field")
                })?;
                Ok(Self::Text {
                    text: Text::from(text),
                })
            }
            "tool_use" => {
                let id = value.get("id").and_then(Value::as_str).ok_or_else(|| {
                    de::Error::custom("tool_use block is missing a string `id` field")
                })?;
                let name = value.get("name").and_then(Value::as_str).ok_or_else(|| {
                    de::Error::custom("tool_use block is missing a string `name` field")
                })?;
                let input = value.get("input").cloned().unwrap_or(Value::Null);
                Ok(Self::ToolUse {
                    id: ToolId::try_from(id).map_err(de::Error::custom)?,
                    name: ToolName::try_from(name).map_err(de::Error::custom)?,
                    input,
                })
            }
            "tool_result" => {
                let tool_use_id = value
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        de::Error::custom(
                            "tool_result block is missing a string `tool_use_id` field",
                        )
                    })?;
                let content = value
                    .get("content")
                    .and_then(tool_result_content)
                    .ok_or_else(|| {
                        de::Error::custom("tool_result block has no string or text-array `content`")
                    })?;
                let is_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(Self::ToolResult {
                    tool_use_id: ToolId::try_from(tool_use_id).map_err(de::Error::custom)?,
                    content,
                    is_error,
                })
            }
            _ => Ok(Self::Raw(value)),
        }
    }
}

fn tool_result_content(value: &Value) -> Option<Text> {
    match value {
        Value::String(text) => Some(Text::from(text.as_str())),
        Value::Array(blocks) => {
            let mut buffer = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    buffer.push_str(text);
                }
            }
            Some(Text::from(buffer))
        }
        _ => None,
    }
}
