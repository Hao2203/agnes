//! What a tool proposes to do, rendered for an approval prompt.

use std::path::PathBuf;

use agnes_message::Text;
use serde::{Deserialize, Serialize};

/// Largest amount of text a preview carries for one side of a diff.
///
/// Previews are for humans, not for the model, so they are deliberately much
/// smaller than tool output.
pub const MAX_PREVIEW_BYTES: usize = 8_000;

/// A tool's description of the effect an approved call would have.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolPreview {
    /// Free-form text, such as the command that would run.
    Text {
        /// The text to show.
        text: Text,
    },
    /// A file mutation, shown as the content before and after.
    Diff {
        /// File that would change.
        path: PathBuf,
        /// Content before the call.
        before: Text,
        /// Content the call would produce.
        after: Text,
    },
}

impl ToolPreview {
    /// Builds a text preview.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: Text::from(text.into()),
        }
    }

    /// Builds a diff preview, truncating each side to
    /// [`MAX_PREVIEW_BYTES`].
    #[must_use]
    pub fn diff(path: impl Into<PathBuf>, before: &str, after: &str) -> Self {
        Self::Diff {
            path: path.into(),
            before: truncate(before),
            after: truncate(after),
        }
    }
}

fn truncate(text: &str) -> Text {
    if text.len() <= MAX_PREVIEW_BYTES {
        return Text::from(text);
    }
    let mut end = MAX_PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Text::from(format!("{}\n… (preview truncated)", &text[..end]))
}

#[cfg(test)]
mod tests {
    use super::{MAX_PREVIEW_BYTES, ToolPreview};

    #[test]
    fn text_previews_serialize_with_a_type_tag() {
        let value = serde_json::to_value(ToolPreview::text("cargo test")).unwrap();
        assert_eq!(value["type"], "text");
        assert_eq!(value["text"], "cargo test");
    }

    #[test]
    fn diffs_round_trip() {
        let preview = ToolPreview::diff("src/lib.rs", "old", "new");
        let encoded = serde_json::to_string(&preview).unwrap();
        let decoded: ToolPreview = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, preview);
    }

    #[test]
    fn diffs_truncate_on_a_char_boundary() {
        let long = "é".repeat(MAX_PREVIEW_BYTES);
        let ToolPreview::Diff { before, .. } = ToolPreview::diff("a.txt", &long, "") else {
            panic!("expected a diff preview");
        };
        assert!(before.as_str().ends_with("… (preview truncated)"));
    }
}
