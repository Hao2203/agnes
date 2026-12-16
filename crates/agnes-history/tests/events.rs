use agnes_history::{
    AbortCategory, EntrySource, Event, EventLogError, EventReaderHandle, EventWriterHandle,
    History, HistoryEntry, InMemoryEventLog, Seq, StoredEvent,
};
use agnes_message::{ContentBlock, Message, Role, Text};
use futures_util::StreamExt;

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: Text::from(text),
        }],
    }
}

async fn drain(mut stream: agnes_history::EventStream) -> Vec<StoredEvent> {
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    events
}

#[tokio::test]
async fn append_assigns_monotonic_sequences_starting_at_one() {
    let log = InMemoryEventLog::new();
    let writer = EventWriterHandle::new(log.clone());
    let reader = EventReaderHandle::new(log);

    assert_eq!(reader.latest_seq().await.unwrap(), Seq::ZERO);
    assert_eq!(writer.append(Event::TurnStarted).await.unwrap(), Seq::START);
    assert_eq!(
        writer
            .append(Event::UserMessage(user("hello")))
            .await
            .unwrap(),
        Seq::from(2)
    );
    assert_eq!(reader.latest_seq().await.unwrap(), Seq::from(2));
}

#[tokio::test]
async fn streams_are_ordered_and_incremental() {
    let log = InMemoryEventLog::new();
    let writer = EventWriterHandle::new(log.clone());
    let reader = EventReaderHandle::new(log);
    for index in 0..3 {
        writer
            .append(Event::UserMessage(user(&format!("m{index}"))))
            .await
            .unwrap();
    }

    let all = drain(reader.stream_from(Seq::ZERO).await.unwrap()).await;
    assert_eq!(
        all.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![Seq::from(1), Seq::from(2), Seq::from(3)]
    );

    let after = drain(reader.stream_from(Seq::from(1)).await.unwrap()).await;
    assert_eq!(
        after.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![Seq::from(2), Seq::from(3)]
    );

    let reverse = drain(reader.stream_reverse(None).await.unwrap()).await;
    assert_eq!(
        reverse.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![Seq::from(3), Seq::from(2), Seq::from(1)]
    );

    let before = drain(reader.stream_reverse(Some(Seq::from(3))).await.unwrap()).await;
    assert_eq!(
        before.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![Seq::from(2), Seq::from(1)]
    );
}

#[tokio::test]
async fn empty_log_has_no_events() {
    let log = InMemoryEventLog::new();
    let reader = EventReaderHandle::new(log);
    assert_eq!(reader.latest_seq().await.unwrap(), Seq::ZERO);
    assert_eq!(
        drain(reader.stream_from(Seq::ZERO).await.unwrap())
            .await
            .len(),
        0
    );
}

#[tokio::test]
async fn paired_reader_sees_appended_events() {
    let log = InMemoryEventLog::new();
    let writer = EventWriterHandle::new(log.clone());
    let reader = EventReaderHandle::new(log);

    writer.append(Event::TurnStarted).await.unwrap();
    assert_eq!(reader.latest_seq().await.unwrap(), Seq::START);
    let events = drain(reader.stream_from(Seq::ZERO).await.unwrap()).await;
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn concurrent_appends_lose_nothing() {
    let log = InMemoryEventLog::new();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let writer = EventWriterHandle::new(log.clone());
        tasks.push(tokio::spawn(async move {
            writer.append(Event::TurnStarted).await.unwrap()
        }));
    }
    let mut sequences = Vec::new();
    for task in tasks {
        sequences.push(task.await.unwrap());
    }
    sequences.sort();
    assert_eq!(sequences, (1..=8).map(Seq::from).collect::<Vec<_>>());

    let reader = EventReaderHandle::new(log);
    assert_eq!(reader.latest_seq().await.unwrap(), Seq::from(8));
}

#[test]
fn history_entries_keep_provenance_and_clone_independently() {
    let entries = vec![
        HistoryEntry {
            source: EntrySource::Event(Seq::START),
            message: user("one"),
        },
        HistoryEntry {
            source: EntrySource::Downstream(Seq::from(2)),
            message: user("two"),
        },
    ];
    let history = History::from_entries(entries.clone(), Some(Seq::from(2)));

    assert_eq!(history.entries(), entries.as_slice());
    assert_eq!(history.messages().len(), 2);
    assert_eq!(history.materialized_through(), Some(Seq::from(2)));
    assert_eq!(history.summarized_through(), None);
    assert_eq!(history.context().len(), 2);

    let clone = history.clone();
    assert_eq!(clone.entries(), history.entries());
    assert_eq!(clone.materialized_through(), Some(Seq::from(2)));
}

#[test]
fn abort_categories_are_typed() {
    let event = Event::TurnAborted {
        turn_start: Seq::START,
        category: Some(AbortCategory::Cancelled),
        reason: Some(Text::from("stop")),
    };
    let encoded = serde_json::to_string(&event).unwrap();
    let decoded: Event = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, event);
}

#[tokio::test]
async fn backend_errors_are_displayable() {
    let error = EventLogError::Backend {
        message: Text::from("down"),
    };
    assert_eq!(error.to_string(), "The event log backend failed: down.");
    assert_eq!(
        EventLogError::Poisoned.to_string(),
        "The event log lock is poisoned."
    );
}
