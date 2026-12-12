//! Context policy contracts and the default replay strategy.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use agnes_history::{
    DownstreamEvent, EntrySource, Event, EventLogError, EventReaderHandle, History, HistoryEntry,
    Seq,
};
use agnes_message::{Message, Text};
use agnes_provider::Usage;
use async_trait::async_trait;
use futures_util::StreamExt;
use thiserror::Error;

/// A request to rebuild a read model from the log only.
#[derive(Debug, Clone, Copy)]
pub struct RestoreRequest<'a> {
    /// The next turn's start sequence.
    pub turn_start: Seq,
    /// Materialize through this sequence; `None` means the latest.
    pub through: Option<Seq>,
    /// Trace identifier, empty until K1.
    pub trace_id: &'a str,
}

/// Capabilities a policy may use while materializing.
#[derive(Debug, Clone, Copy)]
pub struct PolicyCapabilities<'a> {
    /// Summarization capability; `None` in J1a.
    pub summarizer: Option<&'a SummarizerHandle>,
    /// Trace identifier, empty until K1.
    pub trace_id: &'a str,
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
}

/// Produces summaries on behalf of a context policy.
pub trait Summarizer: Send + Sync {
    /// Summarizes `messages`.
    fn summarize(
        &self,
        request: SummarizeRequest<'_>,
    ) -> impl Future<Output = Result<Summary, SummarizeError>> + Send;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// A turn starts, before the first provider request.
    TurnStart,
    /// The engine detected context-budget pressure.
    BudgetPressure,
    /// The provider reported an overflow (K2).
    Overflow,
}

/// One materialization request.
#[derive(Debug, Clone, Copy)]
pub struct MaterializeRequest<'a> {
    /// Why this materialization runs.
    pub trigger: Trigger,
    /// Sequence of the current turn's `TurnStarted`.
    pub turn_start: Seq,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqRange {
    /// First sequence in the interval.
    pub start: Seq,
    /// Last sequence in the interval.
    pub end: Seq,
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

/// A context policy.
pub trait HistoryPolicy: Send + Sync {
    /// Rebuilds a read model from the log only.
    fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;

    /// Materializes a read model during a turn.
    fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;
}

#[async_trait]
trait DynHistoryPolicy: Send + Sync {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError>;

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<Projection, ContextError>;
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

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<Projection, ContextError> {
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

    /// Materializes a read model during a turn.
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
    ) -> Result<Projection, ContextError> {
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
        async move { replay(&reader, request.turn_start, Seq::ZERO).await }
    }

    fn materialize(
        &self,
        _history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send {
        let reader = reader.clone();
        async move { replay(&reader, request.turn_start, Seq::ZERO).await }
    }
}

async fn replay(
    reader: &EventReaderHandle,
    current_turn: Seq,
    after: Seq,
) -> Result<Projection, ContextError> {
    let mut stream = reader.stream_from(after).await?;
    let mut committed = Vec::new();
    let mut open: Option<(Seq, Vec<ProjectedEntry>)> = None;
    let mut last_seq = after;

    while let Some(stored) = stream.next().await {
        let stored = stored?;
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
        materialized_through: last_seq,
        usage: Usage::default(),
    })
}

/// Validates the J1a subset of projection rules.
pub(crate) fn validate_projection(
    projection: &Projection,
    latest_seq: Seq,
) -> Result<(), ContextError> {
    if !projection.appended.is_empty() {
        return Err(ContextError::InvalidProjection {
            message: Text::from("J1a policies may not append downstream events"),
        });
    }
    if projection.usage != Usage::default() {
        return Err(ContextError::InvalidProjection {
            message: Text::from("J1a projections must not report usage"),
        });
    }
    if projection.materialized_through > latest_seq {
        return Err(ContextError::InvalidProjection {
            message: Text::from("projection is ahead of the event log"),
        });
    }

    let mut sources = HashSet::new();
    let mut last_event = Seq::ZERO;
    for entry in &projection.entries {
        let seq = match entry.source {
            ProjectedSource::Event(seq) | ProjectedSource::Downstream(seq) => seq,
            ProjectedSource::Appended(_) => {
                return Err(ContextError::InvalidProjection {
                    message: Text::from("J1a projections may not reference appended events"),
                });
            }
        };
        if seq > projection.materialized_through {
            return Err(ContextError::InvalidProjection {
                message: Text::from("entry is beyond the materialized watermark"),
            });
        }
        if !sources.insert(entry.source) {
            return Err(ContextError::InvalidProjection {
                message: Text::from("duplicate projection source"),
            });
        }
        if let ProjectedSource::Event(seq) = entry.source {
            if seq <= last_event {
                return Err(ContextError::InvalidProjection {
                    message: Text::from("event entries are not in sequence order"),
                });
            }
            last_event = seq;
        }
    }
    Ok(())
}

pub(crate) fn history_from_projection(projection: Projection) -> History {
    let materialized_through = projection.materialized_through;
    let entries = projection
        .entries
        .into_iter()
        .map(|entry| HistoryEntry {
            source: match entry.source {
                ProjectedSource::Event(seq) => EntrySource::Event(seq),
                ProjectedSource::Downstream(seq) => EntrySource::Downstream(seq),
                ProjectedSource::Appended(_) => EntrySource::Downstream(materialized_through),
            },
            message: entry.message,
        })
        .collect();
    History::from_entries(entries, Some(materialized_through))
}

#[cfg(test)]
mod tests {
    use agnes_history::{Event, EventReaderHandle, EventWriter, History, InMemoryEventLog, Seq};
    use agnes_message::{Message, Role, Text};

    use super::{
        HistoryPolicy, MaterializeRequest, PolicyCapabilities, ProjectedSource, RawHistoryPolicy,
        RestoreRequest, Trigger, validate_projection,
    };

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
            model: "test-model",
            max_output_tokens: 100,
            context_budget: None,
            last_input_tokens: None,
            context_window: None,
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

        let projection = RawHistoryPolicy
            .materialize(
                &stale,
                &reader,
                materialize_at(5),
                PolicyCapabilities {
                    summarizer: None,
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

        let projection = RawHistoryPolicy
            .materialize(
                &History::new(),
                &reader,
                materialize_at(seqs[0].get()),
                PolicyCapabilities {
                    summarizer: None,
                    trace_id: "",
                },
            )
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.materialized_through, seqs[1]);
    }

    #[test]
    fn validate_projection_rejects_out_of_order_entries() {
        let projection = super::Projection {
            entries: vec![
                super::ProjectedEntry {
                    source: ProjectedSource::Event(Seq::from(2)),
                    message: message(Role::User, "two"),
                },
                super::ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "one"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };

        assert!(validate_projection(&projection, Seq::from(2)).is_err());
    }
}
