//! Tools the model can call, and the registry that exposes them.
//!
//! The registry validates tool names once at construction so that a turn can
//! build its request without fallible work.
//!
//! File tools take a [`Workspace`] and resolve every path against it; a path
//! that escapes through `..` or a symlink is rejected. Tools that mutate state
//! declare `requires_approval`, and the turn engine consults an [`Approver`]
//! before running them.

mod approver;
mod bash;
mod edit;
mod error;
mod glob_tool;
mod grep;
mod preview;
mod read;
mod registry;
#[cfg(test)]
mod test_support;
mod tool;
mod workspace;
mod write;

pub use approver::{AllowAll, Approval, ApprovalRequest, Approver, DenyAll};
pub use bash::{Bash, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES, MAX_TIMEOUT};
pub use edit::Edit;
pub use error::{RegistryError, ToolError};
pub use glob_tool::{Glob, MAX_RESULTS};
pub use grep::{Grep, MAX_FILE_BYTES, MAX_LINE_BYTES, MAX_MATCHES};
pub use preview::{MAX_PREVIEW_BYTES, ToolPreview};
pub use read::{MAX_BYTES, Read};
pub use registry::ToolRegistry;
pub use tool::Tool;
pub use workspace::Workspace;
pub use write::{MAX_WRITE_BYTES, Write};
