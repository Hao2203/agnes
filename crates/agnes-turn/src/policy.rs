//! Context policy contracts and the default replay strategy.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use agnes_history::{
    DownstreamEvent, EntrySource, Event, EventLogError, EventReaderHandle, History, HistoryEntry,
    Seq,
};
use agnes_message::{ContentBlock, Message, Role, Text, ToolId};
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
#[derive(Debug, Clone, Copy)]
pub struct PolicyCapabilities<'a> {
    /// Summarization capability; `None` when the host configured none.
    pub summarizer: Option<&'a SummarizerHandle>,
    /// Trace identifier of the request, or `""` when the host set none.
    pub trace_id: &'a str,
    /// Signal that aborts the request.
    pub cancellation: &'a Cancellation,
    /// Latest instant at which policy work may finish.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        async move { replay(&reader, request.turn_start, Seq::ZERO, request.through).await }
    }

    fn materialize(
        &self,
        _history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send {
        let reader = reader.clone();
        // `MaterializeRequest` has no `through`: materialization always runs
        // to the latest event.
        async move { replay(&reader, request.turn_start, Seq::ZERO, None).await }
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

/// The current turn's in-memory events, used to check rules 4 and 5.
pub(crate) struct CurrentTurn<'a> {
    pub turn_start: Seq,
    pub messages: &'a [(Seq, Message)],
}

/// Whether a projection may append downstream facts and report usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectionMode {
    /// Restoring from the log: read-only, no appended facts.
    Restore,
    /// Materializing during a turn: may append checkpoint facts.
    Materialize,
}

impl ProjectionMode {
    const fn may_append(self) -> bool {
        matches!(self, Self::Materialize)
    }
}

/// Validates a projection against the kernel's rules 1–6 and 8.
pub(crate) fn validate_projection(
    projection: &Projection,
    latest_seq: Seq,
    current: Option<&CurrentTurn<'_>>,
    mode: ProjectionMode,
) -> Result<(), ContextError> {
    let appended_allowed = mode.may_append();
    let invalid = |message: &'static str| ContextError::InvalidProjection {
        message: Text::from(message),
    };

    // Rule 8: restore must not write. Materialization may append downstream
    // facts and report the usage spent to produce them.
    if !appended_allowed && !projection.appended.is_empty() {
        return Err(invalid(
            "restore projections may not append downstream events",
        ));
    }
    if !appended_allowed && projection.usage != Usage::default() {
        return Err(invalid("restore projections must not report usage"));
    }
    if projection.materialized_through > latest_seq {
        return Err(invalid("projection is ahead of the event log"));
    }
    if latest_seq == Seq::ZERO && projection.materialized_through != Seq::ZERO {
        return Err(invalid("an empty log materializes through ZERO"));
    }

    // Rule 3: the supersession ledger is ordered, disjoint, and within bounds.
    let mut previous_end: Option<Seq> = None;
    for range in &projection.superseded {
        if range.start > range.end {
            return Err(invalid("superseded range starts after it ends"));
        }
        if range.end > latest_seq {
            return Err(invalid("superseded range is beyond the event log"));
        }
        if previous_end.is_some_and(|end| range.start <= end) {
            return Err(invalid("superseded ranges overlap or are unordered"));
        }
        previous_end = Some(range.end);
    }
    let is_superseded = |seq: Seq| {
        projection
            .superseded
            .iter()
            .any(|range| range.start <= seq && seq <= range.end)
    };

    // Rules 1–3: unique sources, ordered event entries, no superseded survivors.
    let mut seen = HashSet::new();
    let mut seen_appended = HashSet::new();
    let mut last_event = Seq::ZERO;
    for entry in &projection.entries {
        let seq = match entry.source {
            ProjectedSource::Event(seq) | ProjectedSource::Downstream(seq) => seq,
            ProjectedSource::Appended(index) => {
                if !appended_allowed {
                    return Err(invalid(
                        "restore projections may not reference appended events",
                    ));
                }
                if index >= projection.appended.len() {
                    return Err(invalid("appended entry index is out of range"));
                }
                if !seen_appended.insert(index) {
                    return Err(invalid("duplicate appended entry index"));
                }
                continue;
            }
        };
        if seq > projection.materialized_through {
            return Err(invalid("entry is beyond the materialized watermark"));
        }
        if !seen.insert(seq) {
            return Err(invalid("duplicate projection source"));
        }
        if let ProjectedSource::Event(seq) = entry.source {
            if seq <= last_event {
                return Err(invalid("event entries are not in sequence order"));
            }
            last_event = seq;
            if is_superseded(seq) {
                return Err(invalid("retained entry falls in a superseded range"));
            }
        }
    }

    if let Some(current) = current {
        validate_current_turn(projection, current)?;
    }

    validate_tool_pairing(&projection.entries)?;
    if matches!(mode, ProjectionMode::Materialize) {
        validate_request_shape(&projection.entries)?;
    }
    Ok(())
}

/// Rules 4–5: the current prompt and current-turn entries are verbatim.
fn validate_current_turn(
    projection: &Projection,
    current: &CurrentTurn<'_>,
) -> Result<(), ContextError> {
    let invalid = |message: &'static str| ContextError::InvalidProjection {
        message: Text::from(message),
    };
    if let Some((prompt_seq, prompt)) = current.messages.first() {
        let retained = projection
            .entries
            .iter()
            .find(|entry| entry.source == ProjectedSource::Event(*prompt_seq));
        match retained {
            Some(entry) if entry.message == *prompt => {}
            _ => return Err(invalid("the current prompt was dropped or rewritten")),
        }
    }
    for entry in &projection.entries {
        if let ProjectedSource::Event(seq) = entry.source {
            if seq > current.turn_start
                && !current
                    .messages
                    .iter()
                    .any(|(known, message)| *known == seq && *message == entry.message)
            {
                return Err(invalid("a current-turn entry does not match the log"));
            }
        }
    }
    Ok(())
}

/// Rule 7: a projection used for the next provider request must be a valid
/// request shape. Restores are not requests and skip this check.
fn validate_request_shape(entries: &[ProjectedEntry]) -> Result<(), ContextError> {
    let invalid = |message: &'static str| ContextError::InvalidProjection {
        message: Text::from(message),
    };
    let Some(first) = entries.first() else {
        return Err(invalid("a materialized context is empty"));
    };
    if first.message.role != Role::User {
        return Err(invalid(
            "a materialized context must start with a user message",
        ));
    }
    if entries
        .last()
        .is_some_and(|last| last.message.role != Role::User)
    {
        return Err(invalid(
            "a materialized context must end with a user message",
        ));
    }
    Ok(())
}

fn validate_tool_pairing(entries: &[ProjectedEntry]) -> Result<(), ContextError> {
    let invalid = |message: &'static str| ContextError::InvalidProjection {
        message: Text::from(message),
    };
    let mut index = 0;
    while index < entries.len() {
        let message = &entries[index].message;
        let uses = tool_uses(message);
        if !tool_results(message).is_empty() && uses.is_empty() {
            return Err(invalid("orphan tool result in the projection"));
        }
        if uses.is_empty() {
            index += 1;
            continue;
        }
        let Some(next) = entries.get(index + 1) else {
            return Err(invalid("a tool use has no matching result"));
        };
        if !tool_uses(&next.message).is_empty() || tool_results(&next.message) != uses {
            return Err(invalid("tool use and result ids do not match"));
        }
        index += 2;
    }
    Ok(())
}

fn tool_uses(message: &Message) -> HashSet<ToolId> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn tool_results(message: &Message) -> HashSet<ToolId> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) fn history_from_projection(projection: Projection) -> History {
    let materialized_through = projection.materialized_through;
    let summarized_through = projection.summarized_through;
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
    let mut history = History::from_entries(entries, Some(materialized_through));
    history.set_summarized_through(summarized_through);
    history
}

#[cfg(test)]
mod tests {
    use agnes_history::{Event, EventReaderHandle, EventWriter, History, InMemoryEventLog, Seq};
    use agnes_message::{Message, Role, Text};
    use agnes_runtime::Cancellation;

    use super::{
        HistoryPolicy, MaterializeRequest, PolicyCapabilities, ProjectedSource, ProjectionMode,
        RawHistoryPolicy, RestoreRequest, Trigger, validate_projection,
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

        let projection = RawHistoryPolicy
            .materialize(
                &History::new(),
                &reader,
                materialize_at(seqs[0].get()),
                capabilities(&cancellation),
            )
            .await
            .unwrap();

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

    #[test]
    fn validate_projection_rejects_overlapping_superseded_ranges() {
        let projection = super::Projection {
            entries: Vec::new(),
            superseded: vec![
                super::SeqRange {
                    start: Seq::START,
                    end: Seq::from(3),
                },
                super::SeqRange {
                    start: Seq::from(3),
                    end: Seq::from(4),
                },
            ],
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(4),
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::from(4), None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_retained_superseded_entry() {
        let projection = super::Projection {
            entries: vec![super::ProjectedEntry {
                source: ProjectedSource::Event(Seq::START),
                message: message(Role::User, "one"),
            }],
            superseded: vec![super::SeqRange {
                start: Seq::START,
                end: Seq::START,
            }],
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_duplicate_sequence_across_kinds() {
        let projection = super::Projection {
            entries: vec![
                super::ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "one"),
                },
                super::ProjectedEntry {
                    source: ProjectedSource::Downstream(Seq::START),
                    message: message(Role::User, "two"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_rewritten_current_prompt() {
        let projection = super::Projection {
            entries: vec![super::ProjectedEntry {
                source: ProjectedSource::Event(Seq::from(2)),
                message: message(Role::User, "rewritten"),
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };
        let known = [(Seq::from(2), message(Role::User, "original"))];
        let current = super::CurrentTurn {
            turn_start: Seq::START,
            messages: &known,
        };

        assert!(
            validate_projection(
                &projection,
                Seq::from(2),
                Some(&current),
                ProjectionMode::Restore,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_materialized_request_ending_with_assistant() {
        let projection = super::Projection {
            entries: vec![
                super::ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "prompt"),
                },
                super::ProjectedEntry {
                    source: ProjectedSource::Downstream(Seq::from(2)),
                    message: message(Role::Assistant, "answer"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Materialize,)
                .is_err()
        );
        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Restore).is_ok()
        );
    }

    #[test]
    fn validate_projection_rejects_an_orphan_tool_result() {
        let projection = super::Projection {
            entries: vec![super::ProjectedEntry {
                source: ProjectedSource::Event(Seq::START),
                message: Message {
                    role: Role::User,
                    content: vec![agnes_message::ContentBlock::ToolResult {
                        tool_use_id: agnes_message::ToolId::try_from("call_1").unwrap(),
                        content: Text::from("orphan"),
                        is_error: false,
                    }],
                },
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_allows_appended_entries_when_materializing() {
        let projection = super::Projection {
            entries: vec![super::ProjectedEntry {
                source: ProjectedSource::Appended(0),
                message: message(Role::User, "summary"),
            }],
            superseded: vec![super::SeqRange {
                start: Seq::START,
                end: Seq::START,
            }],
            appended: vec![agnes_history::DownstreamEvent {
                kind: Text::from(crate::COMPACTION_KIND),
                payload: serde_json::json!({}),
            }],
            summarized_through: Some(Seq::START),
            materialized_through: Seq::START,
            usage: agnes_provider::Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Materialize).is_ok()
        );
        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_an_out_of_range_appended_index() {
        let projection = super::Projection {
            entries: vec![super::ProjectedEntry {
                source: ProjectedSource::Appended(1),
                message: message(Role::User, "summary"),
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Materialize)
                .is_err()
        );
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

        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Restore).is_err()
        );
    }
}
