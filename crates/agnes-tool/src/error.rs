use agnes_message::Text;
use thiserror::Error;

/// Failures a tool can report to the model.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ToolError {
    /// The model supplied arguments the tool cannot use.
    #[error("invalid tool input: {message}")]
    InvalidInput {
        /// Description of the problem.
        message: Text,
    },
    /// Reading or writing a file failed.
    #[error("failed to access {path}: {source}")]
    Io {
        /// The path involved.
        path: Text,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The requested content exceeds what the tool will return.
    #[error("{path} is larger than the {limit} byte limit")]
    TooLarge {
        /// The path involved.
        path: Text,
        /// The byte limit that was exceeded.
        limit: usize,
    },
    /// The path resolves outside every workspace root.
    #[error("{path} is outside the workspace")]
    PathOutsideWorkspace {
        /// The path as supplied by the model.
        path: Text,
    },
    /// A command ran but did not succeed, or could not finish.
    #[error("command failed: {message}")]
    CommandFailed {
        /// Exit status and captured output.
        message: Text,
    },
    /// An upstream API, database, or other external system failed.
    #[error("external tool failure: {message}")]
    External {
        /// Description of the failure.
        message: Text,
    },
    /// The tool exceeded its execution time limit.
    #[error("tool timed out after {after_ms} ms")]
    Timeout {
        /// The limit that was exceeded, in milliseconds.
        after_ms: u64,
    },
    /// The tool chose to abandon the call in response to cancellation.
    #[error("tool call was cancelled")]
    Cancelled,
}

/// Errors returned while building a [`ToolRegistry`](crate::ToolRegistry).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum RegistryError {
    /// A tool reported a name that is not a valid
    /// [`ToolName`](agnes_message::ToolName).
    #[error("invalid tool name {name:?}: {source}")]
    InvalidName {
        /// The offending name.
        name: Text,
        /// Why validation failed.
        #[source]
        source: agnes_message::ToolNameError,
    },
    /// Two tools share the same name.
    #[error("duplicate tool name `{0}`")]
    Duplicate(agnes_message::ToolName),
}
