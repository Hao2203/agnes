//! Context policy contracts and the default replay strategy.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use agnes_history::{DownstreamEvent, Event, EventLogError, EventReaderHandle, History, Seq};
use agnes_message::{Message, Text};
use agnes_provider::Usage;
use agnes_runtime::Cancellation;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// A request to summarize messages.
#[derive(Debug)]
pub struct SummarizeRequest<'a> {
    /// Messages to summarize.
    pub messages: &'a [Message],
    /// Model to ask.
    pub model: &'a str,
    /// Output token cap.
    pub max_output_tokens: u32,
    /// Stable key the host may use for caching.
    pub idempotency_key: &'a str,
}

/// The result of a summarization request.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    /// Summary text.
    pub text: Text,
    /// Model that produced it.
    pub model: Text,
    /// Tokens consumed.
    pub usage: Usage,
}

/// Failures a summarizer can report.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SummarizeError {
    /// The summarizer is not available.
    #[error("summarizer unavailable: {message}")]
    Unavailable {
        /// Description of the problem.
        message: Text,
    },
    /// The summarizer failed.
    #[error("summarizer failed: {message}")]
    Failed {
        /// Description of the problem.
        message: Text,
    },
    /// The summarizer returned unusable output.
    #[error("summarizer returned invalid output: {message}")]
    InvalidOutput {
        /// Description of the problem.
        message: Text,
    },
    /// The provider rejected the request as exceeding its context window.
    ///
    /// Policies may retry with less input; the kernel has no other use for
    /// this category.
    #[error("summarizer context overflow: {message}")]
    Overflow {
        /// Description of the problem.
        message: Text,
    },
}

/// Produces summaries on behalf of a context policy.
pub trait Summarizer: Send + Sync {
    /// Summarizes `messages`.
    fn summarize(
        &self,
        request: SummarizeRequest<'_>,
    ) -> impl Future<Output = Result<Summary, SummarizeError>> + Send;
}

impl<T> Summarizer for Arc<T>
where
    T: Summarizer + ?Sized,
{
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError> {
        (**self).summarize(request).await
    }
}

#[async_trait]
trait DynSummarizer: Send + Sync {
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError>;
}

#[async_trait]
impl<T> DynSummarizer for T
where
    T: Summarizer,
{
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError> {
        Summarizer::summarize(self, request).await
    }
}

/// A cloneable, object-safe summarizer handle.
#[derive(Clone)]
pub struct SummarizerHandle(Arc<dyn DynSummarizer>);

impl fmt::Debug for SummarizerHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SummarizerHandle")
            .finish_non_exhaustive()
    }
}

impl SummarizerHandle {
    /// Wraps a summarizer for runtime-polymorphic use.
    #[must_use]
    pub fn new<T>(summarizer: T) -> Self
    where
        T: Summarizer + 'static,
    {
        Self(Arc::new(summarizer))
    }

    /// Summarizes `messages`.
    ///
    /// # Errors
    ///
    /// Returns the summarizer's failure.
    pub async fn summarize(
        &self,
        request: SummarizeRequest<'_>,
    ) -> Result<Summary, SummarizeError> {
        self.0.summarize(request).await
    }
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
    #[error("event log failed: {message}")]
    Store {
        /// Description of the problem.
        message: Text,
    },
    /// The policy returned an invalid projection.
    #[error("invalid context projection: {message}")]
    InvalidProjection {
        /// Description of the problem.
        message: Text,
    },
    /// The policy itself failed.
    #[error("context policy failed: {message}")]
    Policy {
        /// Description of the problem.
        message: Text,
    },
}

impl From<EventLogError> for ContextError {
    fn from(error: EventLogError) -> Self {
        Self::Store {
            message: Text::from(error.to_string()),
        }
    }
}

/// The default policy: replay valid turns and never compress.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawHistoryPolicy;

impl HistoryPolicy for RawHistoryPolicy {
    fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send {
        let reader = reader.clone();
        async move { replay(&reader, request.turn_start, Seq::ZERO, request.through).await }
    }

    fn materialize(
        &self,
        _history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<MaterializeOutcome, ContextError>> + Send {
        let reader = reader.clone();
        // `MaterializeRequest` has no `through`: materialization always runs
        // to the latest event.
        async move {
            replay(&reader, request.turn_start, Seq::ZERO, None)
                .await
                .map(MaterializeOutcome::Projection)
        }
    }
}

async fn replay(
    reader: &EventReaderHandle,
    current_turn: Seq,
    after: Seq,
    through: Option<Seq>,
) -> Result<Projection, ContextError> {
    let mut stream = reader.stream_from(after).await?;
    let mut committed = Vec::new();
    let mut open: Option<(Seq, Vec<ProjectedEntry>)> = None;
    let mut last_seq = after;

    while let Some(stored) = stream.next().await {
        let stored = stored?;
        if through.is_some_and(|limit| stored.seq > limit) {
            break;
        }
        last_seq = stored.seq;
        match stored.event {
            Event::TurnStarted => {
                // A new turn without a terminator means the previous one was
                // abandoned; drop it.
                open = Some((stored.seq, Vec::new()));
            }
            Event::UserMessage(message)
            | Event::AssistantMessage(message)
            | Event::ToolResult(message) => {
                let entry = ProjectedEntry {
                    source: ProjectedSource::Event(stored.seq),
                    message,
                };
                if let Some((_, entries)) = &mut open {
                    entries.push(entry);
                } else {
                    committed.push(entry);
                }
            }
            Event::TurnFinished { turn_start } => {
                if let Some((start, entries)) = open.take() {
                    if start == turn_start {
                        committed.extend(entries);
                    }
                }
            }
            Event::TurnAborted { turn_start, .. } => {
                if open.as_ref().is_some_and(|(start, _)| *start == turn_start) {
                    open = None;
                }
            }
            Event::Downstream(_) => {
                // J1a has no downstream consumer; unknown facts are ignored.
            }
        }
    }

    if let Some((start, entries)) = open {
        if start == current_turn {
            committed.extend(entries);
        }
    }

    Ok(Projection {
        entries: committed,
        superseded: Vec::new(),
        appended: Vec::new(),
        summarized_through: None,
        materialized_through: through.map_or(last_seq, |limit| limit.min(last_seq)),
        usage: Usage::default(),
    })
}

#[cfg(test)]
mod tests {
    use agnes_history::{Event, EventReaderHandle, EventWriter, History, InMemoryEventLog, Seq};
    use agnes_message::{Message, Role, Text};
    use agnes_runtime::Cancellation;

    use super::{
        HistoryPolicy, MaterializeOutcome, MaterializeRequest, PolicyCapabilities, ProjectedSource,
        RawHistoryPolicy, RestoreRequest, Trigger,
    };

    fn capabilities(cancellation: &Cancellation) -> PolicyCapabilities<'_> {
        PolicyCapabilities {
            summarizer: None,
            trace_id: "",
            cancellation,
            deadline: None,
        }
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![agnes_message::ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    async fn log_with(events: Vec<Event>) -> (EventReaderHandle, Vec<Seq>) {
        let log = InMemoryEventLog::new();
        let mut seqs = Vec::with_capacity(events.len());
        for event in events {
            seqs.push(log.append(event).await.unwrap());
        }
        (EventReaderHandle::new(log), seqs)
    }

    fn restore_at(turn_start: u64) -> RestoreRequest<'static> {
        RestoreRequest {
            turn_start: Seq::from(turn_start),
            through: None,
            trace_id: "",
        }
    }

    fn materialize_at(turn_start: u64) -> MaterializeRequest<'static> {
        MaterializeRequest {
            trigger: Trigger::TurnStart,
            turn_start: Seq::from(turn_start),
            request_index: 0,
            model: "test-model",
            max_output_tokens: 100,
            context_budget: None,
            last_input_tokens: None,
            context_window: None,
        }
    }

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

    #[tokio::test]
    async fn restore_replays_only_finished_turns() {
        let (reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "one")),
            Event::AssistantMessage(message(Role::Assistant, "two")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "aborted")),
            Event::TurnAborted {
                turn_start: Seq::from(5),
                category: None,
                reason: None,
            },
        ])
        .await;

        let projection = RawHistoryPolicy
            .restore(&reader, restore_at(8))
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 2);
        assert_eq!(
            projection.entries[0].source,
            ProjectedSource::Event(seqs[1])
        );
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(seqs[2])
        );
        assert_eq!(projection.materialized_through, Seq::from(7));
        assert_eq!(projection.appended.len(), 0);
    }

    #[tokio::test]
    async fn restore_keeps_the_turn_being_resumed() {
        let (reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "in flight")),
        ])
        .await;

        let projection = RawHistoryPolicy
            .restore(&reader, restore_at(seqs[0].get()))
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 1);
        assert_eq!(
            projection.entries[0].source,
            ProjectedSource::Event(seqs[1])
        );
        assert_eq!(projection.materialized_through, seqs[1]);
    }

    #[tokio::test]
    async fn restore_ignores_downstream_facts() {
        let (reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "kept")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from("unknown@v1"),
                payload: serde_json::json!({"anything": true}),
            }),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
        ])
        .await;

        let projection = RawHistoryPolicy
            .restore(&reader, restore_at(5))
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.materialized_through, Seq::from(4));
    }

    #[tokio::test]
    async fn materialize_rebuilds_a_stale_read_model() {
        let (reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "one")),
            Event::AssistantMessage(message(Role::Assistant, "two")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
        ])
        .await;
        let stale = History::new();
        let cancellation = Cancellation::new();

        let projection = RawHistoryPolicy
            .materialize(
                &stale,
                &reader,
                materialize_at(5),
                capabilities(&cancellation),
            )
            .await
            .unwrap();
        let MaterializeOutcome::Projection(projection) = projection else {
            panic!("expected a projection");
        };

        assert_eq!(projection.entries.len(), 2);
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(seqs[2])
        );
        assert_eq!(projection.materialized_through, Seq::from(4));
        assert_eq!(projection.superseded.len(), 0);
        assert_eq!(projection.appended.len(), 0);
        assert_eq!(projection.summarized_through, None);
    }

    #[tokio::test]
    async fn materialize_includes_the_turn_that_is_starting() {
        let (reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "current")),
        ])
        .await;

        let cancellation = Cancellation::new();

        let outcome = RawHistoryPolicy
            .materialize(
                &History::new(),
                &reader,
                materialize_at(seqs[0].get()),
                capabilities(&cancellation),
            )
            .await
            .unwrap();
        let MaterializeOutcome::Projection(projection) = outcome else {
            panic!("expected a projection");
        };

        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.materialized_through, seqs[1]);
    }

    #[tokio::test]
    async fn restore_stops_at_the_requested_through() {
        let (reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "one")),
            Event::AssistantMessage(message(Role::Assistant, "two")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(message(Role::User, "after")),
        ])
        .await;

        let projection = RawHistoryPolicy
            .restore(
                &reader,
                RestoreRequest {
                    turn_start: Seq::from(7),
                    through: Some(seqs[3]),
                    trace_id: "",
                },
            )
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 2);
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(seqs[2])
        );
        assert_eq!(projection.materialized_through, seqs[3]);
    }
}
