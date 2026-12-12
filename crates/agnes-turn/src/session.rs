//! The per-session bundle of event log, read model, and policy.

use std::fmt;

use agnes_history::{
    EntrySource, Event, EventReaderHandle, EventWriterHandle, History, HistoryEntry,
    InMemoryEventLog, Seq,
};

use crate::policy::{
    ContextError, CurrentTurn, HistoryPolicyHandle, MaterializeRequest, PolicyCapabilities,
    RawHistoryPolicy, RestoreRequest, history_from_projection, validate_projection,
};

/// A session's event store, materialized history, and context policy.
///
/// A session expects one active writer. Hosts that share an event log across
/// tasks must serialize turns (a process lock or a distributed lease); the
/// kernel does not provide one.
#[derive(Clone)]
pub struct TurnSession {
    history: History,
    reader: EventReaderHandle,
    writer: EventWriterHandle,
    policy: HistoryPolicyHandle,
}

impl fmt::Debug for TurnSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnSession")
            .field("history", &self.history)
            .field("reader", &self.reader)
            .field("writer", &self.writer)
            .field("policy", &self.policy)
            .finish()
    }
}

impl TurnSession {
    /// Creates a session over an empty event log.
    ///
    /// The caller must ensure the log is empty. A non-empty log needs
    /// [`TurnSession::resume`], which is asynchronous because it rebuilds the
    /// read model.
    #[must_use]
    pub fn new(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Self {
        Self {
            history: History::from_entries(Vec::new(), Some(Seq::ZERO)),
            reader,
            writer,
            policy,
        }
    }

    /// Creates a session backed by a fresh in-memory log and the raw policy.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::in_memory_with_policy(HistoryPolicyHandle::new(RawHistoryPolicy))
    }

    /// Creates an in-memory session with `policy`.
    #[must_use]
    pub fn in_memory_with_policy(policy: HistoryPolicyHandle) -> Self {
        let log = InMemoryEventLog::new();
        Self::new(
            EventReaderHandle::new(log.clone()),
            EventWriterHandle::new(log),
            policy,
        )
    }

    /// Creates a session and restores its read model from the log.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] when the log cannot be read or the policy
    /// returns an invalid projection.
    pub async fn resume(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Result<Self, ContextError> {
        let latest = reader.latest_seq().await.map_err(ContextError::from)?;
        let projection = policy
            .restore(
                &reader,
                RestoreRequest {
                    turn_start: Seq::from(latest.get() + 1),
                    through: None,
                    trace_id: "",
                },
            )
            .await?;
        validate_projection(&projection, latest, None)?;
        Ok(Self {
            history: history_from_projection(projection),
            reader,
            writer,
            policy,
        })
    }

    /// Rebuilds the read model from the log, replacing it only on success.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] when the log cannot be read or the policy
    /// returns an invalid projection.
    pub async fn reload(&mut self) -> Result<(), ContextError> {
        let latest = self.reader.latest_seq().await.map_err(ContextError::from)?;
        let projection = self
            .policy
            .restore(
                &self.reader,
                RestoreRequest {
                    turn_start: Seq::from(latest.get() + 1),
                    through: None,
                    trace_id: "",
                },
            )
            .await?;
        validate_projection(&projection, latest, None)?;
        self.history = history_from_projection(projection);
        Ok(())
    }

    /// The current read model.
    #[must_use]
    pub fn history(&self) -> &History {
        &self.history
    }

    /// The event reader.
    #[must_use]
    pub fn reader(&self) -> &EventReaderHandle {
        &self.reader
    }

    /// The event writer.
    #[must_use]
    pub fn writer(&self) -> &EventWriterHandle {
        &self.writer
    }

    /// Consumes the session and returns its read model.
    #[must_use]
    pub fn into_history(self) -> History {
        self.history
    }

    pub(crate) fn replace_history(&mut self, history: History) {
        self.history = history;
    }

    pub(crate) async fn materialize(
        &mut self,
        request: MaterializeRequest<'_>,
    ) -> Result<(), ContextError> {
        let latest = self.reader.latest_seq().await.map_err(ContextError::from)?;
        let projection = self
            .policy
            .materialize(
                &self.history,
                &self.reader,
                request,
                PolicyCapabilities {
                    summarizer: None,
                    trace_id: "",
                },
            )
            .await?;
        let turn_start = request.turn_start;
        let messages: Vec<(Seq, agnes_message::Message)> = self
            .history
            .entries()
            .iter()
            .filter_map(|entry| match entry.source {
                EntrySource::Event(seq) if seq > turn_start => Some((seq, entry.message.clone())),
                _ => None,
            })
            .collect();
        validate_projection(
            &projection,
            latest,
            Some(&CurrentTurn {
                turn_start,
                messages: &messages,
            }),
        )?;
        self.history = history_from_projection(projection);
        Ok(())
    }

    /// Appends `event` and, when it is contiguous, tails the matching message.
    ///
    /// A gap leaves the message in the read model but does not advance
    /// `materialized_through`; the next materialization rebuilds from the log.
    pub(crate) async fn append(
        &mut self,
        event: Event,
    ) -> Result<Seq, agnes_history::EventLogError> {
        let seq = self.writer.append(event.clone()).await?;
        let contiguous = self
            .history
            .materialized_through()
            .is_some_and(|through| through.get() + 1 == seq.get());
        if let Some(message) = message_of(&event) {
            self.history.push_entry(HistoryEntry {
                source: EntrySource::Event(seq),
                message,
            });
        }
        if contiguous {
            self.history.set_materialized_through(seq);
        }
        Ok(seq)
    }
}

fn message_of(event: &Event) -> Option<agnes_message::Message> {
    match event {
        Event::UserMessage(message)
        | Event::AssistantMessage(message)
        | Event::ToolResult(message) => Some(message.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agnes_history::{Event, EventWriter, InMemoryEventLog};
    use agnes_message::{ContentBlock, Message, Role, Text};

    use super::TurnSession;
    use crate::policy::{
        ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeRequest, PolicyCapabilities,
        RawHistoryPolicy, RestoreRequest,
    };

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    fn always_failing() -> HistoryPolicyHandle {
        HistoryPolicyHandle::new(FailingPolicy)
    }

    /// Fails the second restore call and later; the first one succeeds.
    struct SecondCallFails {
        calls: Arc<AtomicUsize>,
    }

    impl SecondCallFails {
        fn new() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl HistoryPolicy for SecondCallFails {
        fn restore(
            &self,
            reader: &agnes_history::EventReaderHandle,
            request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            let calls = Arc::clone(&self.calls);
            let reader = reader.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) >= 1 {
                    return Err(ContextError::Policy {
                        message: Text::from("restore failed"),
                    });
                }
                RawHistoryPolicy.restore(&reader, request).await
            }
        }

        fn materialize(
            &self,
            _history: &agnes_history::History,
            _reader: &agnes_history::EventReaderHandle,
            _request: MaterializeRequest<'_>,
            _capabilities: PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            std::future::ready(Err(ContextError::Policy {
                message: Text::from("materialize failed"),
            }))
        }
    }

    struct FailingPolicy;

    impl HistoryPolicy for FailingPolicy {
        fn restore(
            &self,
            _reader: &agnes_history::EventReaderHandle,
            _request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            std::future::ready(Err(ContextError::Policy {
                message: Text::from("restore failed"),
            }))
        }

        fn materialize(
            &self,
            _history: &agnes_history::History,
            _reader: &agnes_history::EventReaderHandle,
            _request: MaterializeRequest<'_>,
            _capabilities: PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            std::future::ready(Err(ContextError::Policy {
                message: Text::from("materialize failed"),
            }))
        }
    }

    #[tokio::test]
    async fn resume_on_an_empty_log_starts_at_zero() {
        let log = InMemoryEventLog::new();
        let session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            HistoryPolicyHandle::new(RawHistoryPolicy),
        )
        .await
        .unwrap();

        assert!(session.history().is_empty());
        assert_eq!(
            session.history().materialized_through(),
            Some(agnes_history::Seq::ZERO)
        );
    }

    #[tokio::test]
    async fn resume_rebuilds_a_finished_turn() {
        let log = InMemoryEventLog::new();
        log.append(Event::TurnStarted).await.unwrap();
        log.append(Event::UserMessage(user("hello"))).await.unwrap();
        log.append(Event::TurnFinished {
            turn_start: agnes_history::Seq::START,
        })
        .await
        .unwrap();

        let session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            HistoryPolicyHandle::new(RawHistoryPolicy),
        )
        .await
        .unwrap();

        assert_eq!(session.history().len(), 1);
        assert_eq!(
            session.history().materialized_through(),
            Some(agnes_history::Seq::from(3))
        );
    }

    #[tokio::test]
    async fn a_failed_resume_leaves_the_log_untouched() {
        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());

        let result = TurnSession::resume(
            reader.clone(),
            agnes_history::EventWriterHandle::new(log),
            always_failing(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(reader.latest_seq().await.unwrap(), agnes_history::Seq::ZERO);
    }

    #[tokio::test]
    async fn a_failed_reload_keeps_the_current_read_model() {
        let log = InMemoryEventLog::new();
        log.append(Event::TurnStarted).await.unwrap();
        log.append(Event::UserMessage(user("hello"))).await.unwrap();
        log.append(Event::TurnFinished {
            turn_start: agnes_history::Seq::START,
        })
        .await
        .unwrap();

        let mut session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            HistoryPolicyHandle::new(SecondCallFails::new()),
        )
        .await
        .unwrap();
        let before = session.history().clone();

        assert!(session.reload().await.is_err());
        assert_eq!(session.history(), &before);
    }

    #[tokio::test]
    async fn an_append_gap_does_not_advance_the_watermark() {
        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());
        let writer = agnes_history::EventWriterHandle::new(log.clone());
        let mut session =
            TurnSession::new(reader, writer, HistoryPolicyHandle::new(RawHistoryPolicy));

        // Another writer finishes a whole turn behind the session's back.
        log.append(Event::TurnStarted).await.unwrap();
        log.append(Event::UserMessage(user("written directly")))
            .await
            .unwrap();
        log.append(Event::TurnFinished {
            turn_start: agnes_history::Seq::START,
        })
        .await
        .unwrap();
        let seq = session.append(Event::TurnStarted).await.unwrap();

        assert_eq!(seq, agnes_history::Seq::from(4));
        assert_eq!(
            session.history().materialized_through(),
            Some(agnes_history::Seq::ZERO)
        );
        assert!(session.history().is_empty());

        session.reload().await.unwrap();
        assert_eq!(session.history().materialized_through(), Some(seq));
        assert_eq!(session.history().len(), 1);
    }
}
