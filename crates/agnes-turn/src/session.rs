//! The per-session bundle of event log, read model, and policy.

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::time::Instant;

use agnes_history::{
    EntrySource, Event, EventReaderHandle, EventWriterHandle, History, HistoryEntry,
    InMemoryEventLog, Seq,
};
use agnes_message::Text;
use agnes_provider::Usage;
use agnes_runtime::RequestContext;
use futures_util::StreamExt;

use crate::downstream::{USAGE_KIND, UsagePayload};
use crate::policy::{
    ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeRequest, PolicyCapabilities,
    RawHistoryPolicy, RestoreRequest,
};
use crate::projection::{self, Materialized};
use crate::summarizer::SummarizerHandle;

/// A session's event store and materialized history.
///
/// A session is data only: the context policy and summarizer belong to the
/// turn service. It expects one active writer. Hosts that share an event log
/// across tasks must serialize turns (a process lock or a distributed lease);
/// the kernel does not provide one.
#[derive(Clone)]
pub struct TurnSession {
    history: History,
    reader: EventReaderHandle,
    writer: EventWriterHandle,
    last_input_tokens: Option<u64>,
    _not_sync: PhantomData<Cell<()>>,
}

impl fmt::Debug for TurnSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnSession")
            .field("history", &self.history)
            .field("reader", &self.reader)
            .field("writer", &self.writer)
            .field("last_input_tokens", &self.last_input_tokens)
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
    pub fn new(reader: EventReaderHandle, writer: EventWriterHandle) -> Self {
        Self {
            history: History::from_entries(Vec::new(), Some(Seq::ZERO)),
            reader,
            writer,
            last_input_tokens: None,
            _not_sync: PhantomData,
        }
    }

    /// Creates a session backed by a fresh in-memory log.
    #[must_use]
    pub fn in_memory() -> Self {
        let log = InMemoryEventLog::new();
        Self::new(
            EventReaderHandle::new(log.clone()),
            EventWriterHandle::new(log),
        )
    }

    /// Creates a session and restores its read model from the log.
    ///
    /// If the policy's restore projection fails validation, the session falls
    /// back to replaying raw history from the log.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] when the log cannot be read or the policy
    /// fails.
    pub async fn resume(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Result<Self, ContextError> {
        let restored = restore_read_model(&reader, &policy).await?;
        Ok(Self {
            history: restored.history,
            reader,
            writer,
            last_input_tokens: restored.last_input_tokens,
            _not_sync: PhantomData,
        })
    }

    /// Rebuilds the read model from the log, replacing it only on success.
    ///
    /// If the policy's restore projection fails validation, the read model is
    /// rebuilt by replaying raw history from the log.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] when the log cannot be read or the policy
    /// fails; on error the previous read model is kept.
    pub async fn reload(&mut self, policy: &HistoryPolicyHandle) -> Result<(), ContextError> {
        let restored = restore_read_model(&self.reader, policy).await?;
        self.history = restored.history;
        self.last_input_tokens = restored.last_input_tokens;
        Ok(())
    }

    /// The current read model.
    #[must_use]
    pub fn history(&self) -> &History {
        &self.history
    }

    /// The event reader, for crate-internal diagnostics and tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reader(&self) -> &EventReaderHandle {
        &self.reader
    }

    /// Reads the latest event sequence from the log.
    pub(crate) async fn latest_seq(&mut self) -> Result<Seq, agnes_history::EventLogError> {
        self.reader.latest_seq().await
    }

    /// Flushes the event writer to its persistence boundary.
    pub(crate) async fn flush(&mut self) -> Result<(), agnes_history::EventLogError> {
        self.writer.flush().await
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
        policy: &HistoryPolicyHandle,
        summarizer: Option<&SummarizerHandle>,
        request: MaterializeRequest<'_>,
        context: &RequestContext,
        deadline: Option<Instant>,
    ) -> Result<Option<Materialized>, ContextError> {
        let applied = projection::apply(
            policy,
            &self.history,
            &self.reader,
            &self.writer,
            request,
            PolicyCapabilities {
                summarizer,
                trace_id: context.trace_id().map_or("", Text::as_str),
                cancellation: context.cancellation(),
                deadline,
            },
        )
        .await?;
        let Some(applied) = applied else {
            return Ok(None);
        };
        self.history = applied.history;
        Ok(Some(applied.receipt))
    }

    /// Records the input tokens reported by the latest provider response.
    pub(crate) fn record_usage(&mut self, usage: Usage) {
        self.last_input_tokens = Some(u64::from(usage.input_tokens));
    }

    /// Restores the last input-token count saved by a turn rollback guard.
    pub(crate) fn restore_last_input_tokens(&mut self, value: Option<u64>) {
        self.last_input_tokens = value;
    }

    /// Input tokens reported by the most recent provider response.
    #[must_use]
    pub fn last_input_tokens(&self) -> Option<u64> {
        self.last_input_tokens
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

struct RestoredReadModel {
    history: History,
    last_input_tokens: Option<u64>,
}

async fn restore_read_model(
    reader: &EventReaderHandle,
    policy: &HistoryPolicyHandle,
) -> Result<RestoredReadModel, ContextError> {
    let latest = reader.latest_seq().await.map_err(ContextError::from)?;
    let request = RestoreRequest {
        turn_start: Seq::from(latest.get() + 1),
        through: None,
        trace_id: "",
    };
    let projection = policy.restore(reader, request).await?;
    let history = match projection::restore_history(projection, latest) {
        Ok(history) => history,
        // A policy's restore projection that fails validation (for example a
        // malformed latest checkpoint) must not lock the host out of the log:
        // fall back to replaying the raw facts.
        Err(ContextError::InvalidProjection { .. }) => {
            let raw = RawHistoryPolicy.restore(reader, request).await?;
            projection::restore_history(raw, latest)?
        }
        Err(error) => return Err(error),
    };
    Ok(RestoredReadModel {
        history,
        last_input_tokens: latest_input_tokens(reader).await,
    })
}

async fn latest_input_tokens(reader: &EventReaderHandle) -> Option<u64> {
    let mut stream = reader.stream_reverse(None).await.ok()?;
    while let Some(item) = stream.next().await {
        let stored = item.ok()?;
        if let Event::Downstream(downstream) = stored.event
            && downstream.kind.as_str() == USAGE_KIND
        {
            let payload: UsagePayload = serde_json::from_value(downstream.payload).ok()?;
            return Some(u64::from(payload.input_tokens));
        }
    }
    None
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
    use agnes_runtime::RequestContext;

    use super::TurnSession;
    use crate::policy::{
        ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeOutcome, MaterializeRequest,
        PolicyCapabilities, RawHistoryPolicy, RestoreRequest,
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
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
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
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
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

    struct InvalidRestorePolicy;

    impl HistoryPolicy for InvalidRestorePolicy {
        fn restore(
            &self,
            _reader: &agnes_history::EventReaderHandle,
            _request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            std::future::ready(Ok(crate::policy::Projection {
                entries: Vec::new(),
                superseded: vec![crate::policy::SeqRange {
                    start: agnes_history::Seq::START,
                    end: agnes_history::Seq::from(10),
                }],
                appended: Vec::new(),
                summarized_through: None,
                materialized_through: agnes_history::Seq::START,
                usage: agnes_provider::Usage::default(),
            }))
        }

        fn materialize(
            &self,
            _history: &agnes_history::History,
            _reader: &agnes_history::EventReaderHandle,
            _request: MaterializeRequest<'_>,
            _capabilities: PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
            std::future::ready(Ok(MaterializeOutcome::Unchanged))
        }
    }

    #[tokio::test]
    async fn an_invalid_restore_projection_falls_back_to_raw_history() {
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
            HistoryPolicyHandle::new(InvalidRestorePolicy),
        )
        .await
        .expect("an invalid restore projection falls back to raw history");

        assert_eq!(session.history().len(), 1);
        assert_eq!(session.history().entries()[0].message, user("hello"));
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

        let policy = HistoryPolicyHandle::new(SecondCallFails::new());
        let mut session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            policy.clone(),
        )
        .await
        .unwrap();
        let before = session.history().clone();

        assert!(session.reload(&policy).await.is_err());
        assert_eq!(session.history(), &before);
    }

    struct AppendingPolicy;

    impl HistoryPolicy for AppendingPolicy {
        fn restore(
            &self,
            reader: &agnes_history::EventReaderHandle,
            request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            let reader = reader.clone();
            async move { RawHistoryPolicy.restore(&reader, request).await }
        }

        fn materialize(
            &self,
            _history: &agnes_history::History,
            reader: &agnes_history::EventReaderHandle,
            request: MaterializeRequest<'_>,
            _capabilities: crate::policy::PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
            let reader = reader.clone();
            let turn_start = request.turn_start;
            async move {
                let latest = reader.latest_seq().await.unwrap();
                let prompt_seq = agnes_history::Seq::from(turn_start.get() + 1);
                Ok(MaterializeOutcome::Projection(crate::policy::Projection {
                    entries: vec![
                        crate::policy::ProjectedEntry {
                            source: crate::policy::ProjectedSource::Appended(0),
                            message: user("condensed"),
                        },
                        crate::policy::ProjectedEntry {
                            source: crate::policy::ProjectedSource::Event(prompt_seq),
                            message: user("hello"),
                        },
                    ],
                    superseded: Vec::new(),
                    appended: vec![agnes_history::DownstreamEvent {
                        kind: Text::from("test.compaction@v1"),
                        payload: serde_json::json!({"version": 1}),
                    }],
                    summarized_through: Some(turn_start),
                    materialized_through: latest,
                    usage: agnes_provider::Usage::default(),
                }))
            }
        }
    }

    #[tokio::test]
    async fn materialize_appends_downstream_events_and_resolves_their_sources() {
        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());
        let writer = agnes_history::EventWriterHandle::new(log);
        let mut session = TurnSession::new(reader, writer);
        let policy = HistoryPolicyHandle::new(AppendingPolicy);
        session.append(Event::TurnStarted).await.unwrap();
        session
            .append(Event::UserMessage(user("hello")))
            .await
            .unwrap();

        let materialized = session
            .materialize(
                &policy,
                None,
                MaterializeRequest {
                    trigger: crate::policy::Trigger::TurnStart,
                    turn_start: agnes_history::Seq::START,
                    request_index: 0,
                    model: "test",
                    max_output_tokens: 16,
                    context_budget: None,
                    last_input_tokens: None,
                    context_window: None,
                },
                &RequestContext::new(),
                None,
            )
            .await
            .unwrap();

        let materialized = materialized.expect("the policy changed the read model");
        assert_eq!(materialized.appended, 1);
        assert_eq!(
            materialized.summarized_through,
            Some(agnes_history::Seq::START)
        );
        assert_eq!(session.history().len(), 2);
        assert_eq!(
            session.history().entries()[0].source,
            agnes_history::EntrySource::Downstream(agnes_history::Seq::from(3))
        );
        assert_eq!(
            session.history().entries()[1].source,
            agnes_history::EntrySource::Event(agnes_history::Seq::from(2))
        );
        assert_eq!(
            session.history().materialized_through(),
            Some(agnes_history::Seq::from(3))
        );
        assert_eq!(
            session.history().summarized_through(),
            Some(agnes_history::Seq::START)
        );
    }

    #[tokio::test]
    async fn materialize_rejects_an_invalid_projection_without_writing() {
        struct InvalidPolicy;

        impl HistoryPolicy for InvalidPolicy {
            fn restore(
                &self,
                reader: &agnes_history::EventReaderHandle,
                request: RestoreRequest<'_>,
            ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
            {
                let reader = reader.clone();
                async move { RawHistoryPolicy.restore(&reader, request).await }
            }

            fn materialize(
                &self,
                _history: &agnes_history::History,
                _reader: &agnes_history::EventReaderHandle,
                request: MaterializeRequest<'_>,
                _capabilities: crate::policy::PolicyCapabilities<'_>,
            ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
            {
                let turn_start = request.turn_start;
                std::future::ready(Ok(MaterializeOutcome::Projection(
                    crate::policy::Projection {
                        entries: Vec::new(),
                        superseded: Vec::new(),
                        appended: vec![agnes_history::DownstreamEvent {
                            kind: Text::from("test.compaction@v1"),
                            payload: serde_json::Value::Null,
                        }],
                        summarized_through: None,
                        materialized_through: turn_start,
                        usage: agnes_provider::Usage::default(),
                    },
                )))
            }
        }

        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());
        let writer = agnes_history::EventWriterHandle::new(log.clone());
        let mut session = TurnSession::new(reader, writer);
        let policy = HistoryPolicyHandle::new(InvalidPolicy);
        session.append(Event::TurnStarted).await.unwrap();
        session
            .append(Event::UserMessage(user("hello")))
            .await
            .unwrap();

        assert!(
            session
                .materialize(
                    &policy,
                    None,
                    MaterializeRequest {
                        trigger: crate::policy::Trigger::TurnStart,
                        turn_start: agnes_history::Seq::START,
                        request_index: 0,
                        model: "test",
                        max_output_tokens: 16,
                        context_budget: None,
                        last_input_tokens: None,
                        context_window: None,
                    },
                    &RequestContext::new(),
                    None,
                )
                .await
                .is_err()
        );
        // No downstream fact was written: the log still ends at the prompt.
        assert_eq!(
            agnes_history::EventReader::latest_seq(&log).await.unwrap(),
            agnes_history::Seq::from(2)
        );
    }

    #[tokio::test]
    async fn resume_recovers_the_last_input_tokens_from_the_log() {
        let log = InMemoryEventLog::new();
        log.append(Event::TurnStarted).await.unwrap();
        log.append(Event::UserMessage(user("hello"))).await.unwrap();
        let payload = serde_json::json!({
            "input_tokens": 321,
            "output_tokens": 8,
            "model": "test",
        });
        log.append(Event::Downstream(agnes_history::DownstreamEvent {
            kind: Text::from(crate::downstream::USAGE_KIND),
            payload,
        }))
        .await
        .unwrap();

        let session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            HistoryPolicyHandle::new(RawHistoryPolicy),
        )
        .await
        .unwrap();

        assert_eq!(session.last_input_tokens(), Some(321));
    }

    #[tokio::test]
    async fn an_append_gap_does_not_advance_the_watermark() {
        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());
        let writer = agnes_history::EventWriterHandle::new(log.clone());
        let mut session = TurnSession::new(reader, writer);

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

        session
            .reload(&HistoryPolicyHandle::new(RawHistoryPolicy))
            .await
            .unwrap();
        assert_eq!(session.history().materialized_through(), Some(seq));
        assert_eq!(session.history().len(), 1);
    }

    struct MultiDownstreamPolicy {
        checkpoint_seq: agnes_history::Seq,
        prompt_seq: agnes_history::Seq,
    }

    impl HistoryPolicy for MultiDownstreamPolicy {
        fn restore(
            &self,
            reader: &agnes_history::EventReaderHandle,
            request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<crate::policy::Projection, ContextError>> + Send
        {
            let reader = reader.clone();
            async move { RawHistoryPolicy.restore(&reader, request).await }
        }

        fn materialize(
            &self,
            _history: &agnes_history::History,
            reader: &agnes_history::EventReaderHandle,
            _request: MaterializeRequest<'_>,
            _capabilities: PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
            let reader = reader.clone();
            let checkpoint_seq = self.checkpoint_seq;
            let prompt_seq = self.prompt_seq;
            async move {
                let latest = reader.latest_seq().await.unwrap();
                Ok(MaterializeOutcome::Projection(crate::policy::Projection {
                    entries: vec![
                        crate::policy::ProjectedEntry {
                            source: crate::policy::ProjectedSource::Downstream(checkpoint_seq),
                            message: user("condensed user"),
                        },
                        crate::policy::ProjectedEntry {
                            source: crate::policy::ProjectedSource::Downstream(checkpoint_seq),
                            message: Message {
                                role: Role::Assistant,
                                content: vec![ContentBlock::Text {
                                    text: Text::from("condensed assistant"),
                                }],
                            },
                        },
                        crate::policy::ProjectedEntry {
                            source: crate::policy::ProjectedSource::Event(prompt_seq),
                            message: user("hello"),
                        },
                    ],
                    superseded: Vec::new(),
                    appended: Vec::new(),
                    summarized_through: None,
                    materialized_through: latest,
                    usage: agnes_provider::Usage::default(),
                }))
            }
        }
    }

    #[tokio::test]
    async fn one_checkpoint_can_replace_multiple_messages() {
        let log = InMemoryEventLog::new();
        let reader = agnes_history::EventReaderHandle::new(log.clone());
        let writer = agnes_history::EventWriterHandle::new(log);
        let mut session = TurnSession::new(reader, writer);
        session.append(Event::TurnStarted).await.unwrap();
        let prompt_seq = session
            .append(Event::UserMessage(user("hello")))
            .await
            .unwrap();
        let checkpoint_seq = session
            .append(Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from("test.checkpoint@v1"),
                payload: serde_json::json!({"replacement": ["condensed user", "condensed assistant"]}),
            }))
            .await
            .unwrap();
        let policy = HistoryPolicyHandle::new(MultiDownstreamPolicy {
            checkpoint_seq,
            prompt_seq,
        });

        let materialized = session
            .materialize(
                &policy,
                None,
                MaterializeRequest {
                    trigger: crate::policy::Trigger::BeforeRequest,
                    turn_start: agnes_history::Seq::START,
                    request_index: 1,
                    model: "test",
                    max_output_tokens: 16,
                    context_budget: None,
                    last_input_tokens: None,
                    context_window: None,
                },
                &RequestContext::new(),
                None,
            )
            .await
            .unwrap();

        assert!(materialized.is_some());
        assert_eq!(session.history().len(), 3);
        assert_eq!(
            session.history().entries()[0].source,
            agnes_history::EntrySource::Downstream(checkpoint_seq)
        );
        assert_eq!(
            session.history().entries()[1].source,
            agnes_history::EntrySource::Downstream(checkpoint_seq)
        );
        assert_eq!(
            session.history().entries()[2].source,
            agnes_history::EntrySource::Event(prompt_seq)
        );
        assert_eq!(
            session.history().entries()[0].message,
            user("condensed user")
        );
        assert_eq!(
            session.history().entries()[1].message.content,
            vec![ContentBlock::Text {
                text: Text::from("condensed assistant"),
            }]
        );
    }
}
