use agnes_provider::Usage;
use serde::{Deserialize, Serialize};

/// How an agent call ended.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// The agent produced a final answer.
    Completed,
    /// The agent failed before producing an answer.
    Failed,
    /// The call was cancelled before or while it ran.
    Cancelled,
}

/// An observation emitted while a workflow runs.
///
/// Events are delivered through a broadcast channel: subscribers only see
/// events emitted after they called [`crate::WorkflowContext::subscribe`], and
/// slow subscribers may miss older events when the channel is full.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowEvent {
    /// An agent acquired a concurrency slot and is about to call the provider.
    AgentStarted {
        /// Run-wide sequence number, starting at one.
        seq: u64,
        /// Human-readable label for the call.
        label: String,
        /// Phase names from outermost to innermost.
        phase: Vec<String>,
    },
    /// An attempt failed with a retryable error and another attempt is
    /// scheduled after the reported backoff.
    AgentRetried {
        /// Run-wide sequence number matching [`Self::AgentStarted`].
        seq: u64,
        /// Human-readable label for the call.
        label: String,
        /// Phase names from outermost to innermost.
        phase: Vec<String>,
        /// The one-based number of the attempt that failed.
        attempt: u32,
        /// Backoff applied before the next attempt.
        delay_ms: u64,
        /// Rendered failure.
        error: String,
    },
    /// An agent finished, successfully or not.
    AgentFinished {
        /// Run-wide sequence number matching [`Self::AgentStarted`].
        seq: u64,
        /// Human-readable label for the call.
        label: String,
        /// Phase names from outermost to innermost.
        phase: Vec<String>,
        /// How the call ended.
        status: AgentStatus,
        /// Token usage of a completed call; zero when the call failed or was
        /// cancelled.
        usage: Usage,
        /// Wall-clock time from the first attempt through the last, including
        /// retry backoff but excluding queueing.
        duration_ms: u64,
        /// Rendered error when `status` is not [`AgentStatus::Completed`].
        error: Option<String>,
    },
    /// A free-form message attached to the current phase.
    Log {
        /// Phase names from outermost to innermost.
        phase: Vec<String>,
        /// The message.
        message: String,
    },
}
