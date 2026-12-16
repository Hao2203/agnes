use std::error::Error as StdError;

use agnes_message::Text;
use thiserror::Error;

/// Failures a tool can report to the model.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ToolError {
    /// The model supplied arguments the tool cannot use.
    #[error("The tool input is invalid: {message}.")]
    InvalidInput {
        /// Description of the problem.
        message: Text,
    },
    /// The model supplied arguments that are not valid JSON.
    #[error("The tool arguments are not valid JSON.")]
    InvalidJson {
        /// The decoding failure.
        #[source]
        source: serde_json::Error,
    },
    /// A file's contents were not valid UTF-8.
    #[error("The file {path} is not valid UTF-8.")]
    NotUtf8 {
        /// The path involved.
        path: Text,
        /// The decoding failure.
        #[source]
        source: std::string::FromUtf8Error,
    },
    /// Reading or writing a file failed.
    #[error("The path {path} could not be accessed.")]
    Io {
        /// The path involved.
        path: Text,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The requested content exceeds what the tool will return.
    #[error("The file {path} is larger than the {limit} byte limit.")]
    TooLarge {
        /// The path involved.
        path: Text,
        /// The byte limit that was exceeded.
        limit: usize,
    },
    /// The path resolves outside every workspace root.
    #[error("The path {path} is outside the workspace.")]
    PathOutsideWorkspace {
        /// The path as supplied by the model.
        path: Text,
    },
    /// A command ran but did not succeed, or could not finish.
    #[error("The command failed: {message}.")]
    CommandFailed {
        /// Exit status and captured output.
        message: Text,
    },
    /// An upstream API, database, or other external system failed.
    #[error("The external tool failed: {message}.")]
    External {
        /// Description of the failure.
        message: Text,
    },
    /// The tool exceeded its execution time limit.
    #[error("The tool timed out after {after_ms} ms.")]
    Timeout {
        /// The limit that was exceeded, in milliseconds.
        after_ms: u64,
    },
    /// The tool chose to abandon the call in response to cancellation.
    #[error("The tool call was cancelled.")]
    Cancelled,
    /// A regular expression pattern was invalid.
    #[error("The regular expression {pattern:?} is invalid.")]
    InvalidRegex {
        /// The offending pattern.
        pattern: Text,
        /// The compilation failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// A glob pattern was invalid.
    #[error("The glob pattern {pattern:?} is invalid.")]
    InvalidGlobPattern {
        /// The offending pattern.
        pattern: Text,
        /// The compilation failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// The background search task failed.
    #[error("The search task failed.")]
    SearchFailed {
        /// The task failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// The tool result could not be serialized.
    #[error("The tool result could not be serialized.")]
    Serialization {
        /// The serialization failure.
        #[source]
        source: serde_json::Error,
    },
    /// Another failure was wrapped without adding context.
    #[error(transparent)]
    Wrapped(Box<dyn StdError + Send + Sync>),
}

/// Errors returned while building a [`ToolRegistry`](crate::ToolRegistry).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum RegistryError {
    /// A tool reported a name that is not a valid
    /// [`ToolName`](agnes_message::ToolName).
    #[error("The tool name {name:?} is invalid.")]
    InvalidName {
        /// The offending name.
        name: Text,
        /// Why validation failed.
        #[source]
        source: agnes_message::ToolNameError,
    },
    /// Two tools share the same name.
    #[error("The tool name `{0}` is duplicated.")]
    Duplicate(agnes_message::ToolName),
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use agnes_message::Text;

    use super::ToolError;

    #[test]
    fn display_omits_the_source_and_source_keeps_it() {
        let error = ToolError::Io {
            path: Text::from("notes.txt"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
        };
        assert_eq!(
            error.to_string(),
            "The path notes.txt could not be accessed."
        );
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("missing")
        );
    }
}
