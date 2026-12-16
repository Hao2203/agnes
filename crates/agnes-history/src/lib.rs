//! Conversation facts and the read model materialized from them.
//!
//! [`Event`] values are the append-only facts. An [`EventReader`] streams them
//! back in sequence order, and a [`History`] is a provider-facing read model
//! built from them. The default [`InMemoryEventLog`] is both a reader and a
//! writer; persistent hosts implement the two traits separately.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agnes_message::{Context, Message, Text};
use async_trait::async_trait;
use futures_util::Stream;
use futures_util::stream;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A position in an event log.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seq(u64);

impl Seq {
    /// No event has been written.
    pub const ZERO: Self = Self(0);
    /// The sequence assigned to the first event.
    pub const START: Self = Self(1);

    /// Returns the raw sequence number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for Seq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Why a turn was aborted.
///
/// This is a best-effort classification. Recovery only relies on the turn
/// boundary, so a missing category after a crash is normal.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbortCategory {
    /// The caller cancelled the turn.
    Cancelled,
    /// The turn or provider deadline expired.
    DeadlineExceeded,
    /// A turn budget was exhausted.
    BudgetExceeded,
    /// The iteration cap was reached.
    TooManyIterations,
    /// The provider failed.
    Provider,
    /// An internal failure occurred.
    Internal,
}

/// An extension fact owned by a policy or the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownstreamEvent {
    /// Versioned kind, such as `kernel.compaction@v1`.
    pub kind: Text,
    /// Payload understood only by the writer.
    pub payload: serde_json::Value,
}

/// A fact in a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A turn began.
    TurnStarted,
    /// The user supplied a prompt.
    UserMessage(Message),
    /// The model produced a message.
    AssistantMessage(Message),
    /// A tool result was fed back to the model.
    ToolResult(Message),
    /// A turn completed successfully.
    TurnFinished {
        /// Sequence of the turn's `TurnStarted`.
        turn_start: Seq,
    },
    /// A turn failed or was cancelled.
    TurnAborted {
        /// Sequence of the turn's `TurnStarted`.
        turn_start: Seq,
        /// Best-effort reason category.
        category: Option<AbortCategory>,
        /// Human-readable detail.
        reason: Option<Text>,
    },
    /// An extension fact.
    Downstream(DownstreamEvent),
}

/// An event with the log-assigned sequence and timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredEvent {
    /// Sequence assigned by the writer.
    pub seq: Seq,
    /// Wall-clock time assigned by the store, in milliseconds.
    pub recorded_at_millis: i64,
    /// The fact.
    pub event: Event,
}

/// Failures reported by an event store.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum EventLogError {
    /// The store cannot currently be reached.
    #[error("The event log is unavailable: {message}.")]
    Unavailable {
        /// Description of the problem.
        message: Text,
    },
    /// An event could not be encoded or decoded.
    #[error("The event could not be encoded: {message}.")]
    Encoding {
        /// Description of the problem.
        message: Text,
    },
    /// The backing store failed.
    #[error("The event log backend failed: {message}.")]
    Backend {
        /// Description of the problem.
        message: Text,
    },
    /// A lock protecting the event log was poisoned by a failed writer.
    #[error("The event log lock is poisoned.")]
    Poisoned,
}

/// A boxed stream of stored events.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StoredEvent, EventLogError>> + Send>>;

/// Reads events from a session log.
pub trait EventReader: Send + Sync {
    /// Streams events with `seq > after`, ascending.
    fn stream_from(
        &self,
        after: Seq,
    ) -> impl Future<Output = Result<EventStream, EventLogError>> + Send;

    /// Streams events with `seq < before`, descending. `None` starts at the
    /// latest event.
    fn stream_reverse(
        &self,
        before: Option<Seq>,
    ) -> impl Future<Output = Result<EventStream, EventLogError>> + Send;

    /// The latest assigned sequence, or [`Seq::ZERO`] for an empty log.
    fn latest_seq(&self) -> impl Future<Output = Result<Seq, EventLogError>> + Send;
}

/// Appends events to a session log.
pub trait EventWriter: Send + Sync {
    /// Appends one event and returns the assigned sequence.
    fn append(&self, event: Event) -> impl Future<Output = Result<Seq, EventLogError>> + Send;

    /// Flushes the persistence boundary. After this returns, previously
    /// appended events should be durable.
    fn flush(&self) -> impl Future<Output = Result<(), EventLogError>> + Send;
}

#[async_trait]
trait DynEventReader: Send + Sync {
    async fn stream_from(&self, after: Seq) -> Result<EventStream, EventLogError>;
    async fn stream_reverse(&self, before: Option<Seq>) -> Result<EventStream, EventLogError>;
    async fn latest_seq(&self) -> Result<Seq, EventLogError>;
}

#[async_trait]
impl<T> DynEventReader for T
where
    T: EventReader,
{
    async fn stream_from(&self, after: Seq) -> Result<EventStream, EventLogError> {
        EventReader::stream_from(self, after).await
    }

    async fn stream_reverse(&self, before: Option<Seq>) -> Result<EventStream, EventLogError> {
        EventReader::stream_reverse(self, before).await
    }

    async fn latest_seq(&self) -> Result<Seq, EventLogError> {
        EventReader::latest_seq(self).await
    }
}

#[async_trait]
trait DynEventWriter: Send + Sync {
    async fn append(&self, event: Event) -> Result<Seq, EventLogError>;
    async fn flush(&self) -> Result<(), EventLogError>;
}

#[async_trait]
impl<T> DynEventWriter for T
where
    T: EventWriter,
{
    async fn append(&self, event: Event) -> Result<Seq, EventLogError> {
        EventWriter::append(self, event).await
    }

    async fn flush(&self) -> Result<(), EventLogError> {
        EventWriter::flush(self).await
    }
}

/// A cloneable, object-safe reader handle.
#[derive(Clone)]
pub struct EventReaderHandle(Arc<dyn DynEventReader>);

impl fmt::Debug for EventReaderHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventReaderHandle")
            .finish_non_exhaustive()
    }
}

impl EventReaderHandle {
    /// Wraps a reader for runtime-polymorphic use.
    #[must_use]
    pub fn new<T>(reader: T) -> Self
    where
        T: EventReader + 'static,
    {
        Self(Arc::new(reader))
    }

    /// Streams events with `seq > after`, ascending.
    ///
    /// # Errors
    ///
    /// Returns the store's failure.
    pub async fn stream_from(&self, after: Seq) -> Result<EventStream, EventLogError> {
        self.0.stream_from(after).await
    }

    /// Streams events with `seq < before`, descending.
    ///
    /// # Errors
    ///
    /// Returns the store's failure.
    pub async fn stream_reverse(&self, before: Option<Seq>) -> Result<EventStream, EventLogError> {
        self.0.stream_reverse(before).await
    }

    /// Returns the latest sequence.
    ///
    /// # Errors
    ///
    /// Returns the store's failure.
    pub async fn latest_seq(&self) -> Result<Seq, EventLogError> {
        self.0.latest_seq().await
    }
}

/// A cloneable, object-safe writer handle.
#[derive(Clone)]
pub struct EventWriterHandle(Arc<dyn DynEventWriter>);

impl fmt::Debug for EventWriterHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventWriterHandle")
            .finish_non_exhaustive()
    }
}

impl EventWriterHandle {
    /// Wraps a writer for runtime-polymorphic use.
    #[must_use]
    pub fn new<T>(writer: T) -> Self
    where
        T: EventWriter + 'static,
    {
        Self(Arc::new(writer))
    }

    /// Appends one event.
    ///
    /// # Errors
    ///
    /// Returns the store's failure.
    pub async fn append(&self, event: Event) -> Result<Seq, EventLogError> {
        self.0.append(event).await
    }

    /// Flushes the persistence boundary.
    ///
    /// # Errors
    ///
    /// Returns the store's failure.
    pub async fn flush(&self) -> Result<(), EventLogError> {
        self.0.flush().await
    }
}

/// The default in-memory event store.
///
/// Clones share the same log. `append` and `latest_seq` use a standard mutex;
/// stream methods clone a snapshot under the lock and never hold it across an
/// await point.
#[derive(Debug, Clone, Default)]
pub struct InMemoryEventLog {
    events: Arc<Mutex<Vec<StoredEvent>>>,
}

impl InMemoryEventLog {
    /// Creates an empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of every stored event.
    #[must_use]
    pub fn events(&self) -> Vec<StoredEvent> {
        self.events.lock().map_or_default(|events| events.clone())
    }
}

fn lock_error() -> EventLogError {
    EventLogError::Poisoned
}

impl InMemoryEventLog {
    fn snapshot_from(&self, after: Seq) -> Result<Vec<StoredEvent>, EventLogError> {
        let events = self.events.lock().map_err(|_| lock_error())?;
        Ok(events
            .iter()
            .filter(|stored| stored.seq > after)
            .cloned()
            .collect())
    }

    fn snapshot_reverse(&self, before: Option<Seq>) -> Result<Vec<StoredEvent>, EventLogError> {
        let events = self.events.lock().map_err(|_| lock_error())?;
        let mut selected = events
            .iter()
            .filter(|stored| before.is_none_or(|seq| stored.seq < seq))
            .cloned()
            .collect::<Vec<_>>();
        selected.reverse();
        Ok(selected)
    }

    fn snapshot_latest(&self) -> Result<Seq, EventLogError> {
        let events = self.events.lock().map_err(|_| lock_error())?;
        Ok(events.last().map_or(Seq::ZERO, |stored| stored.seq))
    }

    fn append_event(&self, event: Event) -> Result<Seq, EventLogError> {
        let mut events = self.events.lock().map_err(|_| lock_error())?;
        let seq = events
            .last()
            .map_or(Seq::START, |stored| Seq::from(stored.seq.get() + 1));
        events.push(StoredEvent {
            seq,
            recorded_at_millis: jiff::Timestamp::now().as_millisecond(),
            event,
        });
        Ok(seq)
    }
}

impl EventReader for InMemoryEventLog {
    fn stream_from(
        &self,
        after: Seq,
    ) -> impl Future<Output = Result<EventStream, EventLogError>> + Send {
        let events = self.snapshot_from(after);
        async move {
            let events = events?;
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))) as EventStream)
        }
    }

    fn stream_reverse(
        &self,
        before: Option<Seq>,
    ) -> impl Future<Output = Result<EventStream, EventLogError>> + Send {
        let events = self.snapshot_reverse(before);
        async move {
            let events = events?;
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))) as EventStream)
        }
    }

    fn latest_seq(&self) -> impl Future<Output = Result<Seq, EventLogError>> + Send {
        let latest = self.snapshot_latest();
        async move { latest }
    }
}

impl EventWriter for InMemoryEventLog {
    fn append(&self, event: Event) -> impl Future<Output = Result<Seq, EventLogError>> + Send {
        let result = self.append_event(event);
        async move { result }
    }

    fn flush(&self) -> impl Future<Output = Result<(), EventLogError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// Where a [`HistoryEntry`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntrySource {
    /// A core event.
    Event(Seq),
    /// A downstream event.
    Downstream(Seq),
    /// A summary introduced by a compaction event.
    Summary {
        /// Sequence of the compaction event.
        compaction: Seq,
    },
}

/// One provider-facing message in a [`History`].
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    /// The fact this entry was derived from.
    pub source: EntrySource,
    /// The message sent to the provider.
    pub message: Message,
}

/// A materialized, provider-facing view of a session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    entries: Vec<HistoryEntry>,
    messages: Vec<Message>,
    materialized_through: Option<Seq>,
    summarized_through: Option<Seq>,
}

impl History {
    /// Creates an empty history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a history from entries and a materialization watermark.
    #[must_use]
    pub fn from_entries(entries: Vec<HistoryEntry>, materialized_through: Option<Seq>) -> Self {
        let messages = entries.iter().map(|entry| entry.message.clone()).collect();
        Self {
            entries,
            messages,
            materialized_through,
            summarized_through: None,
        }
    }

    /// Returns a read-only view of the whole history.
    #[must_use]
    pub fn context(&self) -> Context<'_> {
        Context::new(&self.messages)
    }

    /// Returns the messages, oldest first.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Returns the entries, oldest first.
    #[must_use]
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// The highest sequence included in this read model.
    #[must_use]
    pub fn materialized_through(&self) -> Option<Seq> {
        self.materialized_through
    }

    /// The highest sequence represented by a summary, if any.
    #[must_use]
    pub fn summarized_through(&self) -> Option<Seq> {
        self.summarized_through
    }

    /// Number of messages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Returns `true` when no messages are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Iterates over the messages, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter()
    }

    /// Appends one entry to the read model.
    ///
    /// This mutates provenance and is meant for the session layer that owns
    /// the write side; hosts should consume [`History`] read-only.
    pub fn push_entry(&mut self, entry: HistoryEntry) {
        self.messages.push(entry.message.clone());
        self.entries.push(entry);
    }

    /// Advances the materialization watermark.
    ///
    /// This is meant for the session layer that owns the write side; hosts
    /// should consume [`History`] read-only.
    pub fn set_materialized_through(&mut self, seq: Seq) {
        self.materialized_through = Some(seq);
    }

    /// Records the highest sequence a summary represents.
    ///
    /// This is meant for the session or policy layer that owns the write
    /// side; hosts should consume [`History`] read-only.
    pub fn set_summarized_through(&mut self, seq: Option<Seq>) {
        self.summarized_through = seq;
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::{ContentBlock, Role};

    use super::{EntrySource, History, HistoryEntry, Seq};

    fn message(text: &str) -> agnes_message::Message {
        agnes_message::Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: agnes_message::Text::from(text),
            }],
        }
    }

    fn entry(seq: u64, text: &str) -> HistoryEntry {
        HistoryEntry {
            source: EntrySource::Event(Seq::from(seq)),
            message: message(text),
        }
    }

    #[test]
    fn entries_and_messages_stay_in_order() {
        let mut history = History::new();
        history.push_entry(entry(1, "one"));
        history.push_entry(entry(2, "two"));

        assert_eq!(history.len(), 2);
        assert_eq!(
            history
                .entries()
                .iter()
                .map(|entry| entry.source)
                .collect::<Vec<_>>(),
            vec![
                EntrySource::Event(Seq::START),
                EntrySource::Event(Seq::from(2))
            ]
        );
        assert_eq!(history.context().len(), 2);
    }

    #[test]
    fn materialized_through_is_monotonic_metadata() {
        let mut history = History::new();
        assert_eq!(history.materialized_through(), None);
        history.set_materialized_through(Seq::START);
        assert_eq!(history.materialized_through(), Some(Seq::START));
        history.set_materialized_through(Seq::from(2));
        assert_eq!(history.materialized_through(), Some(Seq::from(2)));
    }

    #[test]
    fn from_entries_rebuilds_the_message_cache() {
        let history =
            History::from_entries(vec![entry(1, "one"), entry(2, "two")], Some(Seq::from(2)));
        assert_eq!(history.messages().len(), 2);
        assert_eq!(history.context().len(), 2);
        assert_eq!(history.summarized_through(), None);
    }

    #[test]
    fn clones_are_independent() {
        let history = History::from_entries(vec![entry(1, "one")], Some(Seq::START));
        let mut clone = history.clone();
        clone.push_entry(entry(2, "two"));
        assert_eq!(history.len(), 1);
        assert_eq!(clone.len(), 2);
    }
}
