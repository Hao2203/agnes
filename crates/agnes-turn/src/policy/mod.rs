//! Context policy contracts, projection vocabulary, and the built-in policies.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use agnes_history::{DownstreamEvent, EventLogError, EventReaderHandle, History, Seq};
use agnes_message::{Message, Text};
use agnes_provider::Usage;
use agnes_runtime::Cancellation;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::summarizer::SummarizerHandle;

/// A request to rebuild a read model from the log only.
#[derive(Debug, Clone, Copy)]
pub struct RestoreRequest<'a> {
    /// The next turn's start sequence.
    pub turn_start: Seq,
    /// Materialize through this sequence; `None` means the latest.
    pub through: Option<Seq>,
    /// Trace identifier of the request, or `""` when the host set none.
    pub trace_id: &'a str,
}

/// Capabilities a policy may use while materializing.
///
/// The kernel passes the request's trace identifier, cancellation signal, and
/// effective deadline so a policy can stop work the host no longer wants.
/// Policies must reach models only through [`Self::summarizer`], honor
/// cancellation, and finish by the deadline.
#[derive(Debug, Clone, Copy)]
pub struct PolicyCapabilities<'a> {
    /// Summarization capability; `None` when the host configured none.
    pub summarizer: Option<&'a SummarizerHandle>,
    /// Trace identifier of the request, or `""` when the host set none.
    pub trace_id: &'a str,
    /// Signal that aborts the request.
    pub cancellation: &'a Cancellation,
    /// Latest wall-clock instant at which policy work may finish.
    ///
    /// This deadline is expressed in wall-clock time: unlike the engine's
    /// active-time turn budget, time spent while the host is not polling the
    /// turn stream is not excluded.
    pub deadline: Option<Instant>,
}

/// Why materialization ran.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// A turn starts, before the first provider request.
    TurnStart,
    /// The engine detected context-budget pressure.
    BudgetPressure,
    /// Before a subsequent provider request in the same turn.
    BeforeRequest,
    /// The provider reported an overflow (K2).
    Overflow,
}

impl Trigger {
    /// Stable name used in checkpoints and event payloads.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnStart => "turn_start",
            Self::BudgetPressure => "budget_pressure",
            Self::BeforeRequest => "before_request",
            Self::Overflow => "overflow",
        }
    }
}

/// One materialization request.
///
/// The engine calls `materialize` once before every provider request: once
/// with [`Trigger::TurnStart`] and index 0 for the first request, then after
/// each batch of tool results with [`Trigger::BudgetPressure`] or
/// [`Trigger::BeforeRequest`] and the next request's zero-based
/// [`Self::request_index`]. It is not called when no further provider request
/// will follow (for example after hitting the iteration cap).
#[derive(Debug, Clone, Copy)]
pub struct MaterializeRequest<'a> {
    /// Why this materialization runs.
    pub trigger: Trigger,
    /// Sequence of the current turn's `TurnStarted`.
    pub turn_start: Seq,
    /// Zero-based index of the provider request that will follow, within
    /// this turn.
    pub request_index: u32,
    /// Model that will receive the context.
    pub model: &'a str,
    /// Per-response output token cap.
    pub max_output_tokens: u32,
    /// Optional input-token budget.
    pub context_budget: Option<u64>,
    /// Input tokens from the most recent provider response.
    pub last_input_tokens: Option<u64>,
    /// Optional model context window.
    pub context_window: Option<u64>,
}

impl MaterializeRequest<'_> {
    /// Whether the latest input-token count has reached the effective budget.
    ///
    /// Uses the explicit budget when configured, otherwise derives one from
    /// the context window by reserving the output cap.
    #[must_use]
    pub fn under_pressure(&self) -> bool {
        under_pressure(
            self.context_budget,
            self.context_window,
            self.max_output_tokens,
            self.last_input_tokens,
        )
    }
}

/// Single budget-pressure rule shared by the engine and context policies.
pub(crate) fn under_pressure(
    context_budget: Option<u64>,
    context_window: Option<u64>,
    max_output_tokens: u32,
    last_input_tokens: Option<u64>,
) -> bool {
    let budget = context_budget.or_else(|| {
        context_window.map(|window| window.saturating_sub(u64::from(max_output_tokens)))
    });
    match (budget, last_input_tokens) {
        (Some(budget), Some(tokens)) => tokens >= budget,
        _ => false,
    }
}

/// One entry in a projection.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedEntry {
    /// Where the message came from.
    pub source: ProjectedSource,
    /// The message itself.
    pub message: Message,
}

/// Where a projected entry came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectedSource {
    /// A core event.
    Event(Seq),
    /// A downstream event.
    Downstream(Seq),
    /// Index into `Projection::appended`.
    Appended(usize),
}

/// An inclusive sequence interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqRange {
    /// First sequence in the interval.
    pub start: Seq,
    /// Last sequence in the interval.
    pub end: Seq,
}

/// The result of asking a policy to materialize a read model.
///
/// [`MaterializeOutcome::Unchanged`] is a typed no-op: the engine does not
/// write the log, change the read model, or emit usage or compaction events.
/// [`MaterializeOutcome::Projection`] is validated before anything is
/// written; see [`HistoryPolicy::materialize`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum MaterializeOutcome {
    /// The policy did not change the read model and produced no usage.
    Unchanged,
    /// A candidate read model to validate and apply.
    Projection(Projection),
}

/// A candidate read model returned by a policy.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    /// Complete new read model.
    pub entries: Vec<ProjectedEntry>,
    /// Event intervals replaced by summaries or removed entries.
    pub superseded: Vec<SeqRange>,
    /// Downstream facts the policy wants appended.
    pub appended: Vec<DownstreamEvent>,
    /// Last sequence covered by a summary.
    pub summarized_through: Option<Seq>,
    /// Sequence the policy claims to have processed.
    pub materialized_through: Seq,
    /// Token usage consumed while projecting.
    pub usage: Usage,
}

/// A context policy that rebuilds and projects a session read model.
///
/// A policy owns the meaning of its projections; the kernel validates their
/// consistency, appends downstream facts, and builds the read model. Policies
/// may hold configuration and caches reconstructible from the log, but must
/// not hold session-level mutable state: the log and its checkpoints are the
/// only source of truth. Policies must not hold a provider directly; model
/// calls go through [`PolicyCapabilities::summarizer`].
///
/// # Validation contract
///
/// Every returned [`Projection`] is checked before use:
///
/// - sources: `Event(seq)` and `Appended(index)` are each unique, `Event`
///   entries are in ascending sequence order, and no retained `Event` or
///   `Downstream` entry falls in a `superseded` range; a single downstream
///   checkpoint may expand into several ordered entries through
///   `Downstream(seq)` with the same `seq`;
/// - bounds: `materialized_through` does not exceed the latest log sequence,
///   `superseded` ranges are ordered, disjoint, non-inverted, and within the
///   log;
/// - current turn: the current prompt is retained as its original
///   `Event(seq)` byte-for-byte, and retained current-turn `Event(seq)`
///   entries match the log read from `turn_start..=latest`; dropped
///   current-turn entries require [`HistoryPolicy::rewrites_current_turn`]
///   and a covering `superseded` range;
/// - shape: tool uses and results stay paired, and a materialized projection
///   starts and ends with a user message.
///
/// For turns before the current one, the kernel trusts the content a policy
/// attaches to `Event(seq)` as coming from the read model; policies must not
/// fabricate earlier event content, and replacements should use
/// `Downstream(seq)` or `Appended(index)`.
pub trait HistoryPolicy: Send + Sync {
    /// Rebuilds a read model from the log only.
    ///
    /// Restore is read-only: it must not call models, write the log, report
    /// usage, append downstream facts, or reference appended entries. When
    /// `request.through` is set, only events up to that sequence may be
    /// considered. The returned projection is validated; if validation
    /// fails, [`TurnSession::resume`](crate::TurnSession::resume) and
    /// [`TurnSession::reload`](crate::TurnSession::reload) fall back to
    /// replaying raw history rather than failing.
    fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;

    /// Whether this policy may rewrite or drop non-prompt entries of the
    /// current turn.
    ///
    /// Defaults to `false`, which requires every current-turn entry to be
    /// retained verbatim. Returning `true` opts into replacing or dropping
    /// current-turn entries other than the prompt: the prompt must stay
    /// verbatim, and every dropped current-turn `Event` sequence must be
    /// covered by a `superseded` range.
    fn rewrites_current_turn(&self) -> bool {
        false
    }

    /// Materializes a read model during a turn.
    ///
    /// Called before every provider request, as described on
    /// [`MaterializeRequest`]. Return [`MaterializeOutcome::Unchanged`] when
    /// nothing changes: the kernel then writes no facts, leaves the read
    /// model untouched, and emits no usage or compaction events. Returning
    /// [`MaterializeOutcome::Projection`] runs the validation contract above
    /// before any fact is appended; only downstream facts in
    /// [`Projection::appended`] are written, and only through the kernel.
    ///
    /// Model work must go through [`PolicyCapabilities::summarizer`], respect
    /// [`PolicyCapabilities::cancellation`] and
    /// [`PolicyCapabilities::deadline`], and report its usage in
    /// [`Projection::usage`] so the engine can charge it to the turn and
    /// enforce the turn budget.
    fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<MaterializeOutcome, ContextError>> + Send;
}

#[async_trait]
trait DynHistoryPolicy: Send + Sync {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError>;

    fn rewrites_current_turn(&self) -> bool;

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError>;
}

#[async_trait]
impl<T> DynHistoryPolicy for T
where
    T: HistoryPolicy,
{
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        HistoryPolicy::restore(self, reader, request).await
    }

    fn rewrites_current_turn(&self) -> bool {
        HistoryPolicy::rewrites_current_turn(self)
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        HistoryPolicy::materialize(self, history, reader, request, capabilities).await
    }
}

/// A cloneable, object-safe history policy handle.
#[derive(Clone)]
pub struct HistoryPolicyHandle(Arc<dyn DynHistoryPolicy>);

impl fmt::Debug for HistoryPolicyHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HistoryPolicyHandle")
            .finish_non_exhaustive()
    }
}

impl HistoryPolicyHandle {
    /// Wraps a policy for runtime-polymorphic use.
    #[must_use]
    pub fn new<T>(policy: T) -> Self
    where
        T: HistoryPolicy + 'static,
    {
        Self(Arc::new(policy))
    }

    /// Rebuilds a read model from the log.
    ///
    /// # Errors
    ///
    /// Returns the policy's failure.
    pub async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        self.0.restore(reader, request).await
    }

    /// Whether this policy may rewrite or drop non-prompt entries of the
    /// current turn.
    #[must_use]
    pub fn rewrites_current_turn(&self) -> bool {
        self.0.rewrites_current_turn()
    }

    /// Materializes a read model during a turn.
    ///
    /// See [`HistoryPolicy::materialize`] for the validation and no-op
    /// contract.
    ///
    /// # Errors
    ///
    /// Returns the policy's failure.
    pub async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        self.0
            .materialize(history, reader, request, capabilities)
            .await
    }
}

/// Failures while restoring or materializing context.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ContextError {
    /// Reading the event log failed.
    #[error("The event log failed.")]
    Store {
        /// The underlying store failure.
        #[source]
        source: EventLogError,
    },
    /// The policy returned an invalid projection.
    #[error("The context projection is invalid: {message}.")]
    InvalidProjection {
        /// Description of the problem.
        message: Text,
    },
    /// The policy itself failed.
    #[error("The context policy failed: {message}.")]
    Policy {
        /// Description of the problem.
        message: Text,
    },
    /// The summarizer failed.
    #[error("The summarizer failed.")]
    Summarizer {
        /// The underlying summarizer failure.
        #[source]
        source: crate::summarizer::SummarizeError,
    },
    /// The compaction checkpoint could not be encoded.
    #[error("The compaction checkpoint could not be encoded.")]
    Encode {
        /// The serialization failure.
        #[source]
        source: serde_json::Error,
    },
}

impl From<EventLogError> for ContextError {
    fn from(source: EventLogError) -> Self {
        Self::Store { source }
    }
}

impl From<crate::summarizer::SummarizeError> for ContextError {
    fn from(source: crate::summarizer::SummarizeError) -> Self {
        Self::Summarizer { source }
    }
}

mod raw;
mod summary;

pub use raw::RawHistoryPolicy;
pub use summary::SummaryHistoryPolicy;

#[cfg(test)]
mod tests {
    use super::Trigger;

    #[test]
    fn trigger_serializes_stable_names() {
        for (trigger, name) in [
            (Trigger::TurnStart, "turn_start"),
            (Trigger::BudgetPressure, "budget_pressure"),
            (Trigger::BeforeRequest, "before_request"),
            (Trigger::Overflow, "overflow"),
        ] {
            let encoded = serde_json::to_string(&trigger).unwrap();
            assert_eq!(encoded, format!("\"{name}\""));
            let decoded: Trigger = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, trigger);
        }
    }
}
