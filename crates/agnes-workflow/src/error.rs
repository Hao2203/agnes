use std::error::Error as StdError;
use std::fmt;

use agnes_agent::{AgentError, BuildError, PromptError, Text, TurnError, Usage};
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

impl StdError for NameProblem {}

/// Failures that abort a whole workflow operation.
///
/// Authors return this type from [`Workflow::run`](crate::Workflow::run). Use
/// [`WorkflowError::failed`] for a workflow-specific failure that has no more
/// specific variant, and [`WorkflowError::failed_with`] to keep the underlying
/// cause in the error chain. Propagating an [`AgentCallError`] with `?` also
/// works: it converts into [`WorkflowError::Agent`] (or
/// [`WorkflowError::Cancelled`] when the run was cancelled).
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
        #[source]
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
    #[error("invalid workflow arguments: {source}")]
    InvalidArgs {
        /// The underlying serde error, kept as the error source.
        #[source]
        source: serde_json::Error,
    },
    /// A workflow's output could not be serialized to JSON.
    #[error("could not serialize the workflow output: {source}")]
    Serialization {
        /// The serialization failure.
        #[source]
        source: serde_json::Error,
    },
    /// A workflow reported a failure of its own.
    #[error("{message}")]
    Failed {
        /// The author-supplied failure.
        message: Text,
        /// The underlying cause, when one is available.
        #[source]
        source: Option<Box<dyn StdError + Send + Sync + 'static>>,
    },
    /// The run was cancelled before it finished.
    #[error("workflow run was cancelled")]
    Cancelled,
    /// An agent call failed while the workflow awaited its result.
    #[error("{0}")]
    Agent(#[source] Box<AgentCallError>),
    /// A prompt could not be built, typically via `?` in a workflow body.
    #[error("{0}")]
    Prompt(#[from] PromptError),
}

impl WorkflowError {
    /// Builds a workflow-specific failure with no underlying cause.
    #[must_use]
    pub fn failed(message: impl Into<Text>) -> Self {
        Self::Failed {
            message: message.into(),
            source: None,
        }
    }

    /// Builds a workflow-specific failure that keeps `source` in the error
    /// chain.
    #[must_use]
    pub fn failed_with(
        message: impl Into<Text>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::Failed {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }
}

impl From<AgentCallError> for WorkflowError {
    fn from(error: AgentCallError) -> Self {
        match error {
            AgentCallError::Cancelled => Self::Cancelled,
            AgentCallError::Workflow(error) => error,
            other => Self::Agent(Box::new(other)),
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
    #[error("{0}")]
    Turn(#[from] TurnError),
    /// A structured call failed, including any nested [`AgentError::Turn`].
    #[error("{0}")]
    Agent(#[from] AgentError),
    /// A per-call system prompt override was invalid.
    #[error("{0}")]
    Config(#[from] BuildError),
    /// A prompt could not be built, typically via `?` in a workflow body.
    #[error("{0}")]
    Prompt(#[from] PromptError),
    /// The call was rejected by a workflow limit.
    #[error("{0}")]
    Workflow(#[from] WorkflowError),
    /// Every attempt of a retried call failed.
    #[error("agent call failed after {attempts} attempts: {source}")]
    RetriesExhausted {
        /// Number of attempts made.
        attempts: u32,
        /// Token usage accumulated across all attempts.
        usage: Usage,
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

impl AgentCallError {
    /// Token usage accumulated before the failure.
    #[must_use]
    pub fn usage(&self) -> Usage {
        match self {
            Self::Turn(error) => error.usage(),
            Self::Agent(error) => error.usage(),
            Self::RetriesExhausted { usage, .. } => *usage,
            Self::Cancelled
            | Self::Config(_)
            | Self::Prompt(_)
            | Self::Workflow(_)
            | Self::Timeout { .. } => Usage::default(),
        }
    }

    /// Whether retrying the whole call may succeed.
    ///
    /// An outer `agent_timeout` (`Timeout`) and retryable turn or agent
    /// failures are retryable. Engine [`TurnError::DeadlineExceeded`],
    /// cancellation, configuration, prompt, workflow-limit, and output-shape
    /// failures are not.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Timeout { .. } => true,
            Self::Turn(error) => error.is_retryable(),
            Self::Agent(error) => error.is_retryable(),
            Self::Cancelled
            | Self::Config(_)
            | Self::Prompt(_)
            | Self::Workflow(_)
            | Self::RetriesExhausted { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use agnes_agent::{BuildError, PromptError, Text, Usage};

    use super::{AgentCallError, NameProblem, WorkflowError};

    #[test]
    fn workflow_error_messages_are_stable() {
        assert_eq!(
            WorkflowError::AgentBudgetExceeded {
                limit: 2,
                requested: 3,
            }
            .to_string(),
            "workflow allows at most 2 agent calls, but attempt 3 exceeds it"
        );
        assert_eq!(
            WorkflowError::TooManyItems { limit: 2, count: 3 }.to_string(),
            "pipeline received at least 3 items, above the limit of 2"
        );
        assert_eq!(
            WorkflowError::InvalidConcurrency.to_string(),
            "pipeline concurrency must be at least 1"
        );
        assert_eq!(
            WorkflowError::TokenBudgetExceeded {
                limit: 100,
                used: 40,
            }
            .to_string(),
            "workflow token budget of 100 is exhausted (40 used)"
        );
        assert_eq!(
            WorkflowError::InvalidWorkflowName {
                name: "a b".to_owned(),
                reason: NameProblem::ContainsWhitespace,
            }
            .to_string(),
            "invalid workflow name \"a b\": the name contains whitespace"
        );
        assert_eq!(
            WorkflowError::DuplicateWorkflow {
                name: "x".to_owned(),
            }
            .to_string(),
            "duplicate workflow name `x`"
        );
        assert_eq!(WorkflowError::failed("boom").to_string(), "boom");
        assert_eq!(
            WorkflowError::Cancelled.to_string(),
            "workflow run was cancelled"
        );
        assert_eq!(
            WorkflowError::Prompt(PromptError::Empty).to_string(),
            "prompt is empty"
        );
        assert_eq!(
            WorkflowError::Agent(Box::new(AgentCallError::Timeout { after_ms: 5 })).to_string(),
            "agent call exceeded the timeout of 5 ms"
        );

        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let rendered = source.to_string();
        assert_eq!(
            WorkflowError::InvalidArgs { source }.to_string(),
            format!("invalid workflow arguments: {rendered}")
        );

        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let rendered = source.to_string();
        assert_eq!(
            WorkflowError::Serialization { source }.to_string(),
            format!("could not serialize the workflow output: {rendered}")
        );
    }

    #[test]
    fn agent_call_error_messages_are_stable() {
        assert_eq!(
            AgentCallError::Cancelled.to_string(),
            "workflow run was cancelled"
        );
        assert_eq!(
            AgentCallError::Timeout { after_ms: 120_000 }.to_string(),
            "agent call exceeded the timeout of 120000 ms"
        );
        assert_eq!(
            AgentCallError::Config(BuildError::InvalidMaxOutput).to_string(),
            "max_output must be greater than zero"
        );
        assert_eq!(
            AgentCallError::RetriesExhausted {
                attempts: 3,
                usage: Usage::default(),
                source: Box::new(AgentCallError::Prompt(PromptError::Empty)),
            }
            .to_string(),
            "agent call failed after 3 attempts: prompt is empty"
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
    fn failed_with_keeps_its_source() {
        let error = WorkflowError::failed_with("summary failed", PromptError::Empty);
        assert_eq!(error.to_string(), "summary failed");
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("prompt is empty")
        );
    }

    #[test]
    fn wrapped_variants_expose_their_source() {
        assert!(WorkflowError::Prompt(PromptError::Empty).source().is_some());
        assert!(
            AgentCallError::Prompt(PromptError::Empty)
                .source()
                .is_some()
        );
        assert!(
            AgentCallError::Config(BuildError::InvalidMaxOutput)
                .source()
                .is_some()
        );
        assert!(
            WorkflowError::InvalidWorkflowName {
                name: String::new(),
                reason: NameProblem::Empty,
            }
            .source()
            .is_some()
        );
    }

    #[test]
    fn serde_failures_keep_their_source() {
        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let error = WorkflowError::InvalidArgs { source };
        assert!(error.source().is_some());

        let source = serde_json::from_str::<u32>("nope").unwrap_err();
        let error = WorkflowError::Serialization { source };
        assert!(error.source().is_some());
    }

    #[test]
    fn agent_errors_convert_to_workflow_errors() {
        let error: WorkflowError = AgentCallError::Cancelled.into();
        assert!(matches!(error, WorkflowError::Cancelled));

        let error: WorkflowError = AgentCallError::Timeout { after_ms: 1 }.into();
        assert!(matches!(error, WorkflowError::Agent(_)));
        assert!(error.source().is_some());

        // A nested workflow rejection is unwrapped rather than boxed twice.
        let error: WorkflowError =
            AgentCallError::Workflow(WorkflowError::InvalidConcurrency).into();
        assert!(matches!(error, WorkflowError::InvalidConcurrency));
    }

    #[test]
    fn agent_call_errors_classify_usage_and_retries() {
        use agnes_agent::{AgentError, StructuredOutputError, TurnError, Usage};

        let usage = Usage {
            input_tokens: 3,
            output_tokens: 4,
        };
        let retryable: AgentCallError = TurnError::Stalled { after_ms: 1, usage }.into();
        assert!(retryable.is_retryable());
        assert_eq!(retryable.usage(), usage);

        let output: AgentCallError = AgentError::Output {
            source: StructuredOutputError::Refused,
            usage,
        }
        .into();
        assert!(!output.is_retryable());
        assert_eq!(output.usage(), usage);

        let exhausted = AgentCallError::RetriesExhausted {
            attempts: 2,
            usage,
            source: Box::new(AgentCallError::Timeout { after_ms: 1 }),
        };
        assert!(!exhausted.is_retryable());
        assert_eq!(exhausted.usage(), usage);
        assert!(AgentCallError::Timeout { after_ms: 1 }.is_retryable());
    }

    #[test]
    fn name_problem_is_an_error_value() {
        let error: &dyn std::error::Error = &NameProblem::Empty;
        assert_eq!(error.to_string(), "the name is empty");
    }

    #[test]
    fn wrapped_failures_keep_their_source() {
        let error = AgentCallError::RetriesExhausted {
            attempts: 3,
            usage: Usage::default(),
            source: Box::new(AgentCallError::Prompt(PromptError::Empty)),
        };
        assert_eq!(
            error.to_string(),
            "agent call failed after 3 attempts: prompt is empty"
        );
        assert!(error.source().is_some());
    }

    #[test]
    fn failed_display_still_formats_text() {
        let error = WorkflowError::failed(Text::from("boom"));
        assert_eq!(error.to_string(), "boom");
    }
}
