use agnes_agent::{AgentError, BuildError, PromptError, TurnError};
use thiserror::Error;

/// Failures that abort a whole workflow operation.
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
    /// A prompt could not be built, typically via `?` in a workflow closure.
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
