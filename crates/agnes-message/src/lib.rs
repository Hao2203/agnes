//! Provider-agnostic message model shared by the Agnes agent crates.
//!
//! These types describe the conversation as it travels to and from an LLM
//! provider. They deliberately avoid depending on any provider crate so that
//! conversation history and the turn loop can share the same messages.
//!
//! Immutable strings are stored with a compact reference-counted representation.
//! That representation is private: public APIs expose only these wrapper types,
//! `&str`, and `Display`.

mod content_block;
mod context;
mod message;
mod prompt;
mod role;
mod text;
mod tool_id;
mod tool_name;
mod tool_spec;

pub use content_block::ContentBlock;
pub use context::Context;
pub use message::Message;
pub use prompt::{Prompt, PromptError};
pub use role::Role;
pub use text::Text;
pub use tool_id::{ToolId, ToolIdError};
pub use tool_name::{ToolName, ToolNameError};
pub use tool_spec::ToolSpec;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{ContentBlock, Prompt, Text, ToolId, ToolName};

    #[test]
    fn text_round_trips_as_a_json_string() {
        let text = Text::from("hello");
        assert_eq!(serde_json::to_string(&text).unwrap(), "\"hello\"");
        let decoded: Text = serde_json::from_str("\"hello\"").unwrap();
        assert_eq!(decoded, text);
    }

    #[test]
    fn prompt_rejects_empty_input() {
        assert!(Prompt::try_from("").is_err());
    }

    #[test]
    fn prompt_rejects_overlong_input() {
        let value = "x".repeat(Prompt::MAX_LEN + 1);
        assert!(Prompt::try_from(value).is_err());
    }

    #[test]
    fn tool_name_accepts_safe_characters() {
        let name = ToolName::try_from("Read-file_2").unwrap();
        assert_eq!(name.as_str(), "Read-file_2");
    }

    #[test]
    fn tool_name_rejects_whitespace() {
        assert!(ToolName::try_from("bad name").is_err());
    }

    #[test]
    fn tool_id_rejects_whitespace() {
        assert!(ToolId::try_from("call 1").is_err());
    }

    #[test]
    fn unknown_blocks_are_preserved_verbatim() {
        let raw = json!({"type": "thinking", "thinking": "hmm", "signature": "sig"});
        let block: ContentBlock = serde_json::from_value(raw.clone()).unwrap();
        assert!(matches!(block, ContentBlock::Raw(_)));
        assert_eq!(serde_json::to_value(&block).unwrap(), raw);
    }

    #[test]
    fn tool_result_accepts_text_block_arrays() {
        let value = json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"}
            ]
        });
        let block: ContentBlock = serde_json::from_value(value).unwrap();
        match block {
            ContentBlock::ToolResult { content, .. } => assert_eq!(content.as_str(), "firstsecond"),
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn tool_use_with_invalid_name_is_rejected() {
        let value = json!({
            "type": "tool_use",
            "id": "call_1",
            "name": "bad name",
            "input": {}
        });
        assert!(serde_json::from_value::<ContentBlock>(value).is_err());
    }
}
