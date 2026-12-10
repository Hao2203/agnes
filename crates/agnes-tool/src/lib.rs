//! Tools the model can call, and the registry that exposes them.
//!
//! The registry validates tool names once at construction so that a turn can
//! build its request without fallible work.
//!
//! File tools take a [`Workspace`] and resolve every path against it; a path
//! that escapes through `..` or a symlink is rejected. Tools that mutate state
//! declare `requires_approval`, and the turn engine consults an [`Approver`]
//! before running them.
//!
//! The concrete tools live in the [`builtin`] module and are re-exported here.

mod approver;
pub mod builtin;
mod error;
mod preview;
mod registry;
#[cfg(test)]
mod test_support;
mod tool;
mod workspace;

pub use approver::{AllowAll, Approval, ApprovalRequest, Approver, DenyAll};
pub use builtin::{
    Bash, DEFAULT_TIMEOUT, Edit, Glob, Grep, MAX_BYTES, MAX_FILE_BYTES, MAX_LINE_BYTES,
    MAX_MATCHES, MAX_OUTPUT_BYTES, MAX_RESULTS, MAX_TIMEOUT, MAX_WRITE_BYTES, Read, Write,
};
pub use error::{RegistryError, ToolError};
pub use preview::{MAX_PREVIEW_BYTES, ToolPreview};
pub use registry::ToolRegistry;
pub use tool::Tool;
pub use workspace::Workspace;
