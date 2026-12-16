//! The default policy: replay valid turns and never compress.

use std::future::Future;

use agnes_history::{EventReaderHandle, History};

use crate::policy::{
    ContextError, HistoryPolicy, MaterializeOutcome, MaterializeRequest, PolicyCapabilities,
    Projection, RestoreRequest,
};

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
        async move {
            let scan = crate::scan::scan_log(&reader, request.through, request.turn_start).await?;
            let materialized_through = scan.materialized_through(request.through);
            Ok(crate::scan::raw_projection(
                scan.entries,
                materialized_through,
            ))
        }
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
            let scan = crate::scan::scan_log(&reader, None, request.turn_start).await?;
            let materialized_through = scan.materialized_through(None);
            Ok(MaterializeOutcome::Projection(crate::scan::raw_projection(
                scan.entries,
                materialized_through,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use agnes_history::{Event, EventReaderHandle, EventWriter, History, InMemoryEventLog, Seq};
    use agnes_message::{Message, Role, Text};
    use agnes_runtime::Cancellation;

    use super::RawHistoryPolicy;
    use crate::policy::{
        HistoryPolicy, MaterializeOutcome, MaterializeRequest, PolicyCapabilities, ProjectedSource,
        RestoreRequest, Trigger,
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
