use agnes_agent::{AgentError, BuildError, PromptError, Text, TurnError};
use thiserror::Error;

/// Failures that abort a whole workflow operation.
///
/// Authors return this type from [`Workflow::run`](crate::Workflow::run). Use
/// [`WorkflowError::failed`] for a workflow-specific failure that has no more
/// specific variant.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum WorkflowError {
    /// More agent calls were attempted than the run allows.
    #[error("workflow allows at most {limit} agent calls, but attempt {requested} exceeds it")]
    AgentBudgetExceeded {
        /// The configured run-wide agent budget.
        limit: usize,
        /// The sequence number of the rejected call.
        requested: u64,
    },
    /// A fan-out was given more items than the run allows.
    #[error("pipeline received at least {count} items, above the limit of {limit}")]
    TooManyItems {
        /// The configured item limit.
        limit: usize,
        /// Number of items observed, capped at `limit + 1`.
        count: usize,
    },
    /// The requested pipeline concurrency was zero.
    #[error("pipeline concurrency must be at least 1")]
    InvalidConcurrency,
    /// The run-wide token budget is exhausted.
    #[error("workflow token budget of {limit} is exhausted ({used} used)")]
    TokenBudgetExceeded {
        /// The configured total-token limit.
        limit: u64,
        /// Tokens accounted for when the call was rejected.
        used: u64,
    },
    /// A registered workflow declared a name of the wrong shape.
    #[error("invalid workflow name {name:?}: {reason}")]
    InvalidWorkflowName {
        /// The offending name.
        name: String,
        /// Why the name was rejected.
        reason: &'static str,
    },
    /// Two workflows declared the same name.
    #[error("duplicate workflow name `{name}`")]
    DuplicateWorkflow {
        /// The duplicated name.
        name: String,
    },
    /// The argument object could not be decoded into the workflow's argument
    /// type.
    #[error("invalid workflow arguments: {message}")]
    InvalidArgs {
        /// The decoding failure.
        message: Text,
    },
    /// A workflow's output could not be serialized to JSON.
    #[error("could not serialize the workflow output: {message}")]
    Serialization {
        /// The serialization failure.
        message: Text,
    },
    /// A workflow reported a failure of its own.
    #[error("{message}")]
    Failed {
        /// The author-supplied failure.
        message: Text,
    },
    /// A prompt could not be built, typically via `?` in a workflow body.
    #[error(transparent)]
    Prompt(#[from] PromptError),
}

impl WorkflowError {
    /// Builds a workflow-specific failure.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: Text::from(message.into()),
        }
    }
}

/// The failure of one agent call.
///
/// A pipeline returns one of these per item, so a single failure does not
/// discard the results of its siblings.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AgentCallError {
    /// The run was cancelled before or during the call.
    #[error("workflow run was cancelled")]
    Cancelled,
    /// The provider or the tool loop failed.
    #[error(transparent)]
    Turn(#[from] TurnError),
    /// Structured output could not be produced.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// A per-call system prompt override was invalid.
    #[error(transparent)]
    Config(#[from] BuildError),
    /// A prompt could not be built, typically via `?` in a workflow body.
    #[error(transparent)]
    Prompt(#[from] PromptError),
    /// The call was rejected by a workflow limit.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// One attempt exceeded the configured agent timeout.
    #[error("agent call exceeded the timeout of {after_ms} ms")]
    Timeout {
        /// The configured timeout in milliseconds.
        after_ms: u64,
    },
}
