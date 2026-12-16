//! A move-only proof that one tool call may run.

use std::fmt;
use std::sync::Arc;

use agnes_message::{Text, ToolName};
use agnes_runtime::RequestContext;
use serde_json::Value;
use thiserror::Error;

use crate::{Tool, ToolError};

/// Proof that a tool and one specific input were approved.
///
/// Only [`ToolRegistry::authorize`](crate::ToolRegistry::authorize) constructs
/// this value. It does not implement `Clone` and [`AuthorizedCall::call`]
/// consumes it, so an approved call can run at most once.
#[must_use = "an authorized call that is dropped never runs"]
pub struct AuthorizedCall {
    tool: Arc<dyn Tool>,
    input: Value,
}

impl AuthorizedCall {
    pub(crate) fn new(tool: Arc<dyn Tool>, input: Value) -> Self {
        Self { tool, input }
    }

    /// Runs the approved call.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the tool rejects the input or the work fails.
    pub async fn call(self, context: &RequestContext) -> Result<Text, ToolError> {
        self.tool.call(context, self.input).await
    }
}

impl fmt::Debug for AuthorizedCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizedCall")
            .field("tool", &self.tool.name())
            .finish_non_exhaustive()
    }
}

/// Why a tool call was not authorized.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AuthorizeError {
    /// No tool with this name is registered.
    #[error("The tool `{name}` is unknown.")]
    UnknownTool {
        /// The requested name.
        name: ToolName,
    },
    /// The approval policy denied the call.
    #[error("Permission was denied: {reason}.")]
    Denied {
        /// Why the policy denied it.
        reason: Text,
    },
}
