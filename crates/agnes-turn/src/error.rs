//! Failures that abort a turn and failures that parse a structured result.

use agnes_history::EventLogError;
use agnes_provider::{ProviderError, Usage};
use thiserror::Error;

use crate::policy::ContextError;
use crate::turn::BudgetLimit;

/// Failures returned when parsing a structured turn result.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum StructuredOutputError {
    /// The model declined the request.
    #[error("The model refused the request.")]
    Refused,
    /// The output token budget was exhausted before the JSON was complete.
    #[error("The output was truncated by max_tokens.")]
    Truncated,
    /// The final text was not valid JSON.
    #[error("The model output is not valid JSON.")]
    InvalidJson {
        /// The decoding failure.
        #[source]
        source: serde_json::Error,
    },
}

/// Failures that abort a turn.
///
/// Every variant carries the token usage accumulated before the failure, so
/// callers can account for work the backend already performed.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum TurnError {
    /// The provider could not complete the request.
    #[error("The provider request failed.")]
    Provider {
        /// The underlying provider failure.
        #[source]
        source: ProviderError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// A streamed response made no progress within the configured timeout.
    #[error("The provider stream made no progress for {after_ms} ms.")]
    Stalled {
        /// The configured stall timeout in milliseconds.
        after_ms: u64,
        /// Tokens consumed before the stall.
        usage: Usage,
    },
    /// The model kept requesting tools without finishing.
    #[error("The model did not produce a final answer after {limit} round trips.")]
    TooManyIterations {
        /// The configured round-trip cap.
        limit: usize,
        /// Tokens consumed by the abandoned turn.
        usage: Usage,
    },
    /// The model reached the per-response token budget before finishing a
    /// plain-text answer.
    #[error("The output was truncated by max_tokens.")]
    Truncated {
        /// Tokens consumed before the truncation.
        usage: Usage,
    },
    /// The turn deadline expired before the turn finished.
    #[error("The turn deadline was exceeded.")]
    DeadlineExceeded {
        /// Tokens consumed before the deadline.
        usage: Usage,
    },
    /// The caller cancelled the turn.
    #[error("The turn was cancelled.")]
    Cancelled {
        /// Tokens consumed before cancellation.
        usage: Usage,
    },
    /// A turn budget was exhausted.
    #[error("The turn budget for {limit} was exceeded.")]
    BudgetExceeded {
        /// Which budget ran out.
        limit: BudgetLimit,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// The event log could not be written or read.
    #[error("The event store failed.")]
    Store {
        /// The underlying store failure.
        #[source]
        source: EventLogError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// The context policy could not materialize a read model.
    #[error("The context update failed.")]
    Context {
        /// The underlying policy or store failure.
        #[source]
        source: ContextError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// A turn stream ended without a terminal result or error.
    #[error("The turn stream ended without a result.")]
    Incomplete {
        /// Tokens consumed before the stream ended.
        usage: Usage,
    },
}

impl TurnError {
    /// Token usage accumulated before the failure.
    #[must_use]
    pub fn usage(&self) -> Usage {
        match self {
            Self::Provider { usage, .. }
            | Self::Stalled { usage, .. }
            | Self::TooManyIterations { usage, .. }
            | Self::Truncated { usage }
            | Self::DeadlineExceeded { usage }
            | Self::Cancelled { usage }
            | Self::BudgetExceeded { usage, .. }
            | Self::Store { usage, .. }
            | Self::Context { usage, .. }
            | Self::Incomplete { usage } => *usage,
        }
    }

    /// Adds usage accumulated before this failure, keeping the same error.
    ///
    /// A structured repair turn uses this so the first attempt's tokens are
    /// not lost when the repair itself fails.
    #[must_use]
    pub fn with_added_usage(mut self, extra: Usage) -> Self {
        match &mut self {
            Self::Provider { usage, .. }
            | Self::Stalled { usage, .. }
            | Self::TooManyIterations { usage, .. }
            | Self::Truncated { usage }
            | Self::DeadlineExceeded { usage }
            | Self::Cancelled { usage }
            | Self::BudgetExceeded { usage, .. }
            | Self::Store { usage, .. }
            | Self::Context { usage, .. }
            | Self::Incomplete { usage } => *usage += extra,
        }
        self
    }

    /// Whether retrying the whole operation may succeed.
    ///
    /// A stall or a retryable provider failure is retryable. Deadlines,
    /// cancellations, budgets, truncation, store or context failures, and
    /// incomplete streams are not.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Stalled { .. } => true,
            Self::Provider { source, .. } => source.is_retryable(),
            Self::TooManyIterations { .. }
            | Self::Truncated { .. }
            | Self::DeadlineExceeded { .. }
            | Self::Cancelled { .. }
            | Self::BudgetExceeded { .. }
            | Self::Store { .. }
            | Self::Context { .. }
            | Self::Incomplete { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use agnes_provider::{ProviderError, Usage};

    use super::TurnError;

    #[test]
    fn display_omits_the_source_and_source_keeps_it() {
        let error = TurnError::Provider {
            source: ProviderError::Transport {
                source: Box::new(std::io::Error::other("offline")),
            },
            usage: Usage::default(),
        };
        assert_eq!(error.to_string(), "The provider request failed.");
        assert!(!error.to_string().contains("offline"));
        assert!(error.source().is_some());
    }
}
