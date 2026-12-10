use std::fmt;

use agnes_agent::{AgentError, BuildError, PromptError, Text, TurnError};
use thiserror::Error;

/// Why a workflow name was rejected.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameProblem {
    /// The name was empty.
    Empty,
    /// The name contained whitespace.
    ContainsWhitespace,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("the name is empty"),
            Self::ContainsWhitespace => formatter.write_str("the name contains whitespace"),
        }
    }
}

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
        reason: NameProblem,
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
        /// The underlying serde error, kept as the error source.
        #[source]
        source: serde_json::Error,
    },
    /// A workflow's output could not be serialized to JSON.
    #[error("could not serialize the workflow output: {message}")]
    Serialization {
        /// The serialization failure.
        message: Text,
        /// The underlying serde error, kept as the error source.
        #[source]
        source: serde_json::Error,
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
    pub fn failed(message: impl Into<Text>) -> Self {
        Self::Failed {
            message: message.into(),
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
    /// Every attempt of a retried call failed.
    #[error("agent call failed after {attempts} attempts: {source}")]
    RetriesExhausted {
        /// Number of attempts made.
        attempts: u32,
        /// The last attempt's failure.
        #[source]
        source: Box<AgentCallError>,
    },
    /// One attempt exceeded the configured agent timeout.
    #[error("agent call exceeded the timeout of {after_ms} ms")]
    Timeout {
        /// The configured timeout in milliseconds.
        after_ms: u64,
    },
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use agnes_agent::{PromptError, Text};

    use super::{AgentCallError, NameProblem, WorkflowError};

    #[test]
    fn failure_messages_are_stable() {
        assert_eq!(
            WorkflowError::TooManyItems { limit: 2, count: 3 }.to_string(),
            "pipeline received at least 3 items, above the limit of 2"
        );
        assert_eq!(
            WorkflowError::DuplicateWorkflow {
                name: "x".to_owned(),
            }
            .to_string(),
            "duplicate workflow name `x`"
        );
        assert_eq!(
            WorkflowError::InvalidWorkflowName {
                name: "a b".to_owned(),
                reason: NameProblem::ContainsWhitespace,
            }
            .to_string(),
            "invalid workflow name \"a b\": the name contains whitespace"
        );
    }

    #[test]
    fn failed_accepts_str_and_string() {
        assert_eq!(WorkflowError::failed("boom").to_string(), "boom");
        assert_eq!(
            WorkflowError::failed(String::from("boom")).to_string(),
            "boom"
        );
    }

    #[test]
    fn serde_failures_keep_their_source() {
        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let error = WorkflowError::InvalidArgs {
            message: Text::from("bad"),
            source,
        };
        assert!(error.source().is_some());

        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let error = WorkflowError::Serialization {
            message: Text::from("bad"),
            source,
        };
        assert!(error.source().is_some());
    }

    #[test]
    fn wrapped_failures_keep_their_source() {
        let error = AgentCallError::RetriesExhausted {
            attempts: 3,
            source: Box::new(AgentCallError::Prompt(PromptError::Empty)),
        };
        assert_eq!(
            error.to_string(),
            "agent call failed after 3 attempts: prompt is empty"
        );
        assert!(error.source().is_some());
    }
}
