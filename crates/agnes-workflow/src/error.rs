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
}

/// The failure of one agent call.
///
/// A pipeline returns one of these per item, so a single failure does not
/// discard the results of its siblings.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AgentCallError {
    /// The run was cancelled before the agent could start.
    #[error("workflow run was cancelled before the agent started")]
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
}
