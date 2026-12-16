//! The built-in tools shipped with the crate.
//!
//! These are the capabilities a host gets out of the box: file reading and
//! writing, content search, and shell execution. Each resolves paths through a
//! [`Workspace`](crate::Workspace), and the mutating ones report that they
//! require approval.

use agnes_message::Text;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ToolError;

mod bash;
mod edit;
mod glob_tool;
mod grep;
mod read;
mod write;

/// Decodes tool input into the tool's typed input struct.
pub(crate) fn decode_input<T: DeserializeOwned>(input: Value) -> Result<T, ToolError> {
    serde_json::from_value(input).map_err(|source| ToolError::InvalidJson { source })
}

/// Runs blocking search work, reporting join failures as [`ToolError::SearchFailed`].
pub(crate) async fn run_search<F>(work: F) -> Result<Text, ToolError>
where
    F: FnOnce() -> Result<Text, ToolError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|source| ToolError::SearchFailed {
            source: Box::new(source),
        })?
}

pub use bash::{Bash, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES, MAX_TIMEOUT};
pub use edit::Edit;
pub use glob_tool::{Glob, MAX_RESULTS};
pub use grep::{Grep, MAX_FILE_BYTES, MAX_LINE_BYTES, MAX_MATCHES};
pub use read::{MAX_BYTES, Read};
pub use write::{MAX_WRITE_BYTES, Write};
