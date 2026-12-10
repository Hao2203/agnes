//! The built-in tools shipped with the crate.
//!
//! These are the capabilities a host gets out of the box: file reading and
//! writing, content search, and shell execution. Each resolves paths through a
//! [`Workspace`](crate::Workspace), and the mutating ones report that they
//! require approval.

mod bash;
mod edit;
mod glob_tool;
mod grep;
mod read;
mod write;

pub use bash::{Bash, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES, MAX_TIMEOUT};
pub use edit::Edit;
pub use glob_tool::{Glob, MAX_RESULTS};
pub use grep::{Grep, MAX_FILE_BYTES, MAX_LINE_BYTES, MAX_MATCHES};
pub use read::{MAX_BYTES, Read};
pub use write::{MAX_WRITE_BYTES, Write};
