//! Tools the model can call, and the registry that exposes them.
//!
//! The registry validates tool names once at construction so that a turn can
//! build its request without fallible work.

mod error;
mod read;
mod registry;
mod tool;

pub use error::{RegistryError, ToolError};
pub use read::{MAX_BYTES, Read};
pub use registry::ToolRegistry;
pub use tool::Tool;
