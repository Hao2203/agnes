//! The default summarizing context policy.
//!
//! [`SummaryHistoryPolicy`] replaces the entries before the current turn with
//! one summary message when the engine reports context-budget pressure. The
//! compaction is recorded as a `kernel.compaction@v1` downstream event inside
//! the turn, so a later restore continues from the checkpoint instead of
//! summarizing again.

use agnes_history::{
    DownstreamEvent, EntrySource, Event, EventReaderHandle, History, HistoryEntry, Seq,
};
use agnes_message::{ContentBlock, Message, Role, Text};
use agnes_provider::Usage;
use futures_util::StreamExt;
use serde_json::Value;

use crate::downstream::{COMPACTION_KIND, COMPACTION_VERSION, CompactionCheckpoint};
use crate::policy::{
    ContextError, HistoryPolicy, MaterializeOutcome, MaterializeRequest, PolicyCapabilities,
    ProjectedEntry, ProjectedSource, Projection, RestoreRequest, SeqRange, SummarizeError,
    SummarizeRequest, Trigger,
};

/// The `policy` marker this policy writes into its checkpoints.
pub const SUMMARY_POLICY_ID: &str = "summary@v1";

/// Compacts the conversation by summarizing the entries before the current
/// turn, preserving the current turn verbatim.
#[derive(Debug, Clone, Copy, Default)]
pub struct SummaryHistoryPolicy;

struct OpenTurn {
    start: Seq,
    entries: Vec<ProjectedEntry>,
    checkpoint_seen: bool,
    checkpoint: Option<(Seq, CompactionCheckpoint)>,
}

enum LatestCheckpoint {
    None,
    Valid(Seq, CompactionCheckpoint),
    Invalid,
}

impl HistoryPolicy for SummaryHistoryPolicy {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        let scan = scan_log(reader, request.through, request.turn_start).await?;
        let materialized_through = request
            .through
            .map_or(scan.last_seq, |limit| limit.min(scan.last_seq));
        Ok(match scan.latest {
            LatestCheckpoint::Valid(checkpoint_seq, checkpoint) => projection_from_checkpoint(
                checkpoint_seq,
                checkpoint,
                scan.committed,
                materialized_through,
            ),
            LatestCheckpoint::None | LatestCheckpoint::Invalid => {
                raw_projection(scan.committed, materialized_through)
            }
        })
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        if !under_pressure(&request) {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let Some(last_prior_seq) = prior_last_seq(history, request.turn_start) else {
            // Nothing raw precedes the current turn, so there is nothing to
            // compact. The read model is already the compact form.
            return Ok(MaterializeOutcome::Unchanged);
        };
        let summarizer = capabilities
            .summarizer
            .ok_or_else(|| ContextError::Policy {
                message: Text::from(
                    "context budget pressure requires a summarizer, but none was configured",
                ),
            })?;
        let idempotency_key = format!(
            "{COMPACTION_KIND}:{}:{}",
            last_prior_seq.get(),
            request.model
        );
        let messages = prior_messages(history, request.turn_start);
        let summary = summarize_with_overflow(
            summarizer,
            messages,
            &request,
            &capabilities,
            &idempotency_key,
        )
        .await?;
        build_compaction(
            history,
            reader,
            request,
            summary,
            last_prior_seq,
            idempotency_key,
        )
        .await
        .map(MaterializeOutcome::Projection)
    }
}

struct Scan {
    committed: Vec<ProjectedEntry>,
    latest: LatestCheckpoint,
    last_seq: Seq,
}

async fn scan_log(
    reader: &EventReaderHandle,
    through: Option<Seq>,
    current_turn: Seq,
) -> Result<Scan, ContextError> {
    let mut stream = reader.stream_from(Seq::ZERO).await?;
    let mut committed = Vec::new();
    let mut open: Option<OpenTurn> = None;
    let mut latest = LatestCheckpoint::None;
    let mut last_seq = Seq::ZERO;

    while let Some(item) = stream.next().await {
        let stored = item?;
        if through.is_some_and(|limit| stored.seq > limit) {
            break;
        }
        last_seq = stored.seq;
        match stored.event {
            Event::TurnStarted => {
                open = Some(OpenTurn {
                    start: stored.seq,
                    entries: Vec::new(),
                    checkpoint_seen: false,
                    checkpoint: None,
                });
            }
            Event::UserMessage(message)
            | Event::AssistantMessage(message)
            | Event::ToolResult(message) => {
                let entry = ProjectedEntry {
                    source: ProjectedSource::Event(stored.seq),
                    message,
                };
                match &mut open {
                    Some(turn) => turn.entries.push(entry),
                    None => committed.push(entry),
                }
            }
            Event::TurnFinished { turn_start } => {
                if let Some(turn) = open.take() {
                    if turn.start == turn_start {
                        committed.extend(turn.entries);
                        if turn.checkpoint_seen {
                            latest = match turn.checkpoint {
                                Some(checkpoint) => {
                                    LatestCheckpoint::Valid(checkpoint.0, checkpoint.1)
                                }
                                None => LatestCheckpoint::Invalid,
                            };
                        }
                    }
                }
            }
            Event::TurnAborted { turn_start, .. } => {
                if open.as_ref().is_some_and(|turn| turn.start == turn_start) {
                    open = None;
                }
            }
            Event::Downstream(downstream) => {
                if let Some(turn) = &mut open {
                    if downstream.kind.as_str() == COMPACTION_KIND {
                        turn.checkpoint_seen = true;
                        turn.checkpoint = parse_checkpoint(&downstream.payload, stored.seq)
                            .map(|checkpoint| (stored.seq, checkpoint));
                    }
                }
            }
        }
    }
    if let Some(turn) = open {
        if turn.start == current_turn {
            committed.extend(turn.entries);
        }
    }

    Ok(Scan {
        committed,
        latest,
        last_seq,
    })
}

fn projection_from_checkpoint(
    checkpoint_seq: Seq,
    checkpoint: CompactionCheckpoint,
    committed: Vec<ProjectedEntry>,
    materialized_through: Seq,
) -> Projection {
    let summarized_through = checkpoint.summarized_through;
    let mut entries: Vec<ProjectedEntry> = checkpoint
        .messages
        .into_iter()
        .map(|message| ProjectedEntry {
            source: ProjectedSource::Downstream(checkpoint_seq),
            message,
        })
        .collect();
    entries.extend(committed.into_iter().filter(|entry| match entry.source {
        ProjectedSource::Event(seq) => seq > summarized_through,
        _ => true,
    }));
    Projection {
        entries,
        superseded: checkpoint.superseded,
        appended: Vec::new(),
        summarized_through: Some(summarized_through),
        materialized_through,
        usage: Usage::default(),
    }
}

fn raw_projection(entries: Vec<ProjectedEntry>, materialized_through: Seq) -> Projection {
    Projection {
        entries,
        superseded: Vec::new(),
        appended: Vec::new(),
        summarized_through: None,
        materialized_through,
        usage: Usage::default(),
    }
}

fn prior_last_seq(history: &History, turn_start: Seq) -> Option<Seq> {
    history
        .entries()
        .iter()
        .filter(|entry| matches!(entry.source, EntrySource::Event(seq) if seq < turn_start))
        .filter_map(|entry: &HistoryEntry| match entry.source {
            EntrySource::Event(seq) => Some(seq),
            _ => None,
        })
        .max()
}

fn source_seq(source: EntrySource) -> Option<Seq> {
    match source {
        EntrySource::Event(seq) | EntrySource::Downstream(seq) => Some(seq),
        EntrySource::Summary { .. } => None,
    }
}

fn prior_messages(history: &History, turn_start: Seq) -> Vec<Message> {
    history
        .entries()
        .iter()
        .filter(|entry| source_seq(entry.source).is_some_and(|seq| seq < turn_start))
        .map(|entry| entry.message.clone())
        .collect()
}

async fn summarize_with_overflow(
    summarizer: &crate::policy::SummarizerHandle,
    mut messages: Vec<Message>,
    request: &MaterializeRequest<'_>,
    capabilities: &PolicyCapabilities<'_>,
    idempotency_key: &str,
) -> Result<crate::policy::Summary, ContextError> {
    match summarize(
        summarizer,
        &messages,
        request,
        capabilities,
        idempotency_key,
    )
    .await
    {
        Ok(summary) => Ok(summary),
        Err(SummarizeError::Overflow { .. }) => {
            let drop_count = messages.len() / 2;
            if drop_count == 0 {
                return Err(policy_error(&SummarizeError::Overflow {
                    message: Text::from("a single message exceeds the summarizer window"),
                }));
            }
            messages.drain(..drop_count);
            summarize(
                summarizer,
                &messages,
                request,
                capabilities,
                idempotency_key,
            )
            .await
            .map_err(|error| policy_error(&error))
        }
        Err(error) => Err(policy_error(&error)),
    }
}

async fn build_compaction(
    history: &History,
    reader: &EventReaderHandle,
    request: MaterializeRequest<'_>,
    summary: crate::policy::Summary,
    last_prior_seq: Seq,
    idempotency_key: String,
) -> Result<Projection, ContextError> {
    let summary_message = Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: Text::from(format!("[conversation summary]\n{}", summary.text.as_str())),
        }],
    };
    let mut entries = vec![ProjectedEntry {
        source: ProjectedSource::Appended(0),
        message: summary_message.clone(),
    }];
    entries.extend(
        history
            .entries()
            .iter()
            .filter_map(|entry| match entry.source {
                EntrySource::Event(seq) if seq > request.turn_start => Some(ProjectedEntry {
                    source: ProjectedSource::Event(seq),
                    message: entry.message.clone(),
                }),
                _ => None,
            }),
    );

    let checkpoint = CompactionCheckpoint {
        version: COMPACTION_VERSION,
        policy: Text::from(SUMMARY_POLICY_ID),
        superseded: vec![SeqRange {
            start: Seq::START,
            end: last_prior_seq,
        }],
        summarized_through: last_prior_seq,
        messages: vec![summary_message],
        model: Text::from(request.model),
        usage: summary.usage,
        trigger: Text::from(trigger_name(request.trigger)),
        idempotency_key: Text::from(idempotency_key),
    };
    let payload = serde_json::to_value(&checkpoint).map_err(|error| ContextError::Policy {
        message: Text::from(format!(
            "could not encode the compaction checkpoint: {error}"
        )),
    })?;
    let materialized_through = reader.latest_seq().await?;
    Ok(Projection {
        entries,
        superseded: checkpoint.superseded.clone(),
        appended: vec![DownstreamEvent {
            kind: Text::from(COMPACTION_KIND),
            payload,
        }],
        summarized_through: Some(last_prior_seq),
        materialized_through,
        usage: summary.usage,
    })
}

async fn summarize(
    summarizer: &crate::policy::SummarizerHandle,
    messages: &[Message],
    request: &MaterializeRequest<'_>,
    capabilities: &PolicyCapabilities<'_>,
    idempotency_key: &str,
) -> Result<crate::policy::Summary, SummarizeError> {
    if capabilities.cancellation.is_cancelled() {
        return Err(SummarizeError::Failed {
            message: Text::from("summary cancelled"),
        });
    }
    let call = async {
        let request = SummarizeRequest {
            messages,
            model: request.model,
            max_output_tokens: request.max_output_tokens,
            idempotency_key,
        };
        match capabilities.deadline {
            Some(deadline) => tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                summarizer.summarize(request),
            )
            .await
            .map_err(|_| SummarizeError::Failed {
                message: Text::from("summary deadline exceeded"),
            })?,
            None => summarizer.summarize(request).await,
        }
    };
    tokio::select! {
        biased;
        () = capabilities.cancellation.cancelled() => Err(SummarizeError::Failed {
            message: Text::from("summary cancelled"),
        }),
        result = call => result,
    }
}

fn under_pressure(request: &MaterializeRequest<'_>) -> bool {
    let budget = request.context_budget.or_else(|| {
        request
            .context_window
            .map(|window| window.saturating_sub(u64::from(request.max_output_tokens)))
    });
    match (budget, request.last_input_tokens) {
        (Some(budget), Some(tokens)) => tokens >= budget,
        _ => false,
    }
}

fn policy_error(error: &SummarizeError) -> ContextError {
    ContextError::Policy {
        message: Text::from(error.to_string()),
    }
}

fn trigger_name(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::TurnStart => "turn_start",
        Trigger::BudgetPressure => "budget_pressure",
        Trigger::BeforeRequest => "before_request",
        Trigger::Overflow => "overflow",
    }
}

/// Parses a checkpoint this policy can resume from.
///
/// Unknown versions, policies, and malformed envelopes are ignored: a restore
/// falls back to the raw history rather than failing.
fn parse_checkpoint(payload: &Value, checkpoint_seq: Seq) -> Option<CompactionCheckpoint> {
    let checkpoint: CompactionCheckpoint = serde_json::from_value(payload.clone()).ok()?;
    // The envelope allows a checkpoint to expand into any number of messages,
    // but `summary@v1` always writes and resumes from exactly one summary.
    if checkpoint.version != COMPACTION_VERSION
        || checkpoint.policy.as_str() != SUMMARY_POLICY_ID
        || checkpoint.messages.len() != 1
        || checkpoint.superseded.is_empty()
    {
        return None;
    }
    let mut previous_end: Option<Seq> = None;
    for range in &checkpoint.superseded {
        if range.start > range.end || range.end >= checkpoint_seq {
            return None;
        }
        if previous_end.is_some_and(|end| range.start <= end) {
            return None;
        }
        previous_end = Some(range.end);
    }
    if previous_end != Some(checkpoint.summarized_through) {
        return None;
    }
    Some(checkpoint)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use agnes_history::{
        EntrySource, Event, EventReaderHandle, EventWriter, History, HistoryEntry,
        InMemoryEventLog, Seq,
    };
    use agnes_message::{ContentBlock, Context, Message, Role, Text};
    use agnes_provider::Usage;
    use agnes_runtime::Cancellation;

    use crate::downstream::{COMPACTION_KIND, CompactionCheckpoint};
    use crate::policy::{
        ContextError, HistoryPolicy, MaterializeOutcome, MaterializeRequest, PolicyCapabilities,
        ProjectedSource, Projection, RawHistoryPolicy, RestoreRequest, SeqRange, SummarizeError,
        SummarizeRequest, Summarizer, SummarizerHandle, Summary, Trigger,
    };

    use super::SummaryHistoryPolicy;

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    fn user(text: &str) -> Message {
        message(Role::User, text)
    }

    fn assistant(text: &str) -> Message {
        message(Role::Assistant, text)
    }

    fn event_entry(seq: u64, message: Message) -> HistoryEntry {
        HistoryEntry {
            source: EntrySource::Event(Seq::from(seq)),
            message,
        }
    }

    fn summary_message(text: &str) -> Message {
        user(&format!("[conversation summary]\n{text}"))
    }

    async fn log_with(events: Vec<Event>) -> (InMemoryEventLog, EventReaderHandle, Vec<Seq>) {
        let log = InMemoryEventLog::new();
        let mut seqs = Vec::with_capacity(events.len());
        for event in events {
            seqs.push(log.append(event).await.unwrap());
        }
        let reader = EventReaderHandle::new(log.clone());
        (log, reader, seqs)
    }

    fn restore_request(turn_start: u64) -> RestoreRequest<'static> {
        RestoreRequest {
            turn_start: Seq::from(turn_start),
            through: None,
            trace_id: "",
        }
    }

    fn projection(outcome: MaterializeOutcome) -> Projection {
        match outcome {
            MaterializeOutcome::Projection(projection) => projection,
            MaterializeOutcome::Unchanged => panic!("expected a projection"),
        }
    }

    fn pressure_request(turn_start: u64) -> MaterializeRequest<'static> {
        MaterializeRequest {
            trigger: Trigger::BudgetPressure,
            turn_start: Seq::from(turn_start),
            request_index: 1,
            model: "test-model",
            max_output_tokens: 100,
            context_budget: Some(10),
            last_input_tokens: Some(10),
            context_window: None,
        }
    }

    fn checkpoint_payload(superseded_end: Seq, summary: Message, model: &str) -> serde_json::Value {
        serde_json::to_value(CompactionCheckpoint {
            version: 1,
            policy: Text::from("summary@v1"),
            superseded: vec![SeqRange {
                start: Seq::START,
                end: superseded_end,
            }],
            summarized_through: superseded_end,
            messages: vec![summary],
            model: Text::from(model),
            usage: Usage {
                input_tokens: 5,
                output_tokens: 2,
            },
            trigger: Text::from("turn_start"),
            idempotency_key: Text::from("key"),
        })
        .unwrap()
    }

    struct FakeSummarizer {
        responses: Mutex<Vec<Result<Summary, SummarizeError>>>,
        seen: Mutex<Vec<Vec<Message>>>,
    }

    impl FakeSummarizer {
        fn new(responses: Vec<Result<Summary, SummarizeError>>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<Vec<Message>> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Summarizer for FakeSummarizer {
        fn summarize(
            &self,
            request: SummarizeRequest<'_>,
        ) -> impl std::future::Future<Output = Result<Summary, SummarizeError>> + Send {
            self.seen
                .lock()
                .unwrap()
                .push(Context::new(request.messages).as_slice().to_vec());
            let mut responses = self.responses.lock().unwrap();
            assert!(!responses.is_empty(), "unexpected summarize call");
            std::future::ready(responses.remove(0))
        }
    }

    fn summary(text: &str) -> Summary {
        Summary {
            text: Text::from(text),
            model: Text::from("test-model"),
            usage: Usage {
                input_tokens: 3,
                output_tokens: 4,
            },
        }
    }

    #[test]
    fn trigger_names_cover_before_request() {
        assert_eq!(super::trigger_name(Trigger::TurnStart), "turn_start");
        assert_eq!(
            super::trigger_name(Trigger::BudgetPressure),
            "budget_pressure"
        );
        assert_eq!(
            super::trigger_name(Trigger::BeforeRequest),
            "before_request"
        );
        assert_eq!(super::trigger_name(Trigger::Overflow), "overflow");
    }

    #[tokio::test]
    async fn compacts_the_entries_before_the_current_turn() {
        let prior = [
            event_entry(1, user("old question")),
            event_entry(2, assistant("old answer")),
            event_entry(3, user("another question")),
            event_entry(4, assistant("another answer")),
            event_entry(5, user("third question")),
        ];
        let history = History::from_entries(
            prior
                .iter()
                .cloned()
                .chain([event_entry(8, user("current prompt"))])
                .collect(),
            Some(Seq::from(8)),
        );
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::AssistantMessage(assistant("old answer")),
            Event::UserMessage(user("another question")),
            Event::AssistantMessage(assistant("another answer")),
            Event::UserMessage(user("third question")),
            Event::TurnStarted,
            Event::UserMessage(user("current prompt")),
        ])
        .await;
        let summarizer = FakeSummarizer::new(vec![Ok(summary("condensed"))]);
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));

        let projection = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                pressure_request(7),
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .map(projection)
            .unwrap();

        assert_eq!(summarizer.seen().len(), 1);
        assert_eq!(
            summarizer.seen()[0],
            vec![
                user("old question"),
                assistant("old answer"),
                user("another question"),
                assistant("another answer"),
                user("third question"),
            ]
        );
        assert_eq!(
            projection.superseded,
            vec![SeqRange {
                start: Seq::START,
                end: Seq::from(5),
            }]
        );
        assert_eq!(projection.summarized_through, Some(Seq::from(5)));
        assert_eq!(projection.usage, summary("condensed").usage);
        assert_eq!(projection.materialized_through, Seq::from(8));
        assert_eq!(projection.appended.len(), 1);
        assert_eq!(projection.appended[0].kind.as_str(), COMPACTION_KIND);
        let checkpoint: CompactionCheckpoint =
            serde_json::from_value(projection.appended[0].payload.clone()).unwrap();
        assert_eq!(checkpoint.version, 1);
        assert_eq!(checkpoint.policy.as_str(), "summary@v1");
        assert_eq!(checkpoint.messages, vec![summary_message("condensed")]);
        assert_eq!(checkpoint.model.as_str(), "test-model");
        assert_eq!(checkpoint.trigger.as_str(), "budget_pressure");
        assert_eq!(
            checkpoint.idempotency_key.as_str(),
            "kernel.compaction@v1:5:test-model"
        );
        assert_eq!(projection.entries.len(), 2);
        assert_eq!(projection.entries[0].source, ProjectedSource::Appended(0));
        assert_eq!(projection.entries[0].message, summary_message("condensed"));
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(Seq::from(8))
        );
    }

    #[tokio::test]
    async fn stays_raw_without_budget_pressure() {
        let history = History::from_entries(
            vec![
                event_entry(2, user("old question")),
                event_entry(3, assistant("old answer")),
            ],
            Some(Seq::from(3)),
        );
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::AssistantMessage(assistant("old answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
        ])
        .await;
        let summarizer = FakeSummarizer::new(Vec::new());
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));
        let mut request = pressure_request(4);
        request.last_input_tokens = Some(3);

        let outcome = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                request,
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(summarizer.seen().len(), 0);
        assert_eq!(outcome, MaterializeOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_quiet_turn_keeps_the_current_read_model_instead_of_expanding_it() {
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("first")),
            Event::AssistantMessage(assistant("first answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("second")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(3), summary_message("S1"), "m"),
            }),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
            Event::TurnStarted,
            Event::UserMessage(user("current")),
        ])
        .await;
        let mut history = History::from_entries(
            vec![
                HistoryEntry {
                    source: EntrySource::Downstream(Seq::from(7)),
                    message: summary_message("S1"),
                },
                event_entry(10, user("current")),
            ],
            Some(Seq::from(10)),
        );
        history.set_summarized_through(Some(Seq::from(3)));
        let summarizer = FakeSummarizer::new(Vec::new());
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));

        let outcome = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                MaterializeRequest {
                    trigger: Trigger::TurnStart,
                    turn_start: Seq::from(9),
                    request_index: 0,
                    model: "test-model",
                    max_output_tokens: 100,
                    context_budget: Some(10),
                    last_input_tokens: Some(1),
                    context_window: None,
                },
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(summarizer.seen().len(), 0);
        assert_eq!(outcome, MaterializeOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_second_compaction_folds_the_previous_summary_into_the_new_one() {
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("first")),
            Event::AssistantMessage(assistant("first answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(3), summary_message("S1"), "m"),
            }),
            Event::UserMessage(user("second")),
            Event::AssistantMessage(assistant("second answer")),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
            Event::TurnStarted,
            Event::UserMessage(user("current")),
        ])
        .await;
        let history = History::from_entries(
            vec![
                HistoryEntry {
                    source: EntrySource::Downstream(Seq::from(6)),
                    message: summary_message("S1"),
                },
                event_entry(7, user("second")),
                event_entry(8, assistant("second answer")),
                event_entry(11, user("current")),
            ],
            Some(Seq::from(11)),
        );
        let summarizer = FakeSummarizer::new(vec![Ok(summary("S2"))]);
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));

        let projection = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                MaterializeRequest {
                    trigger: Trigger::TurnStart,
                    turn_start: Seq::from(10),
                    request_index: 0,
                    model: "test-model",
                    max_output_tokens: 100,
                    context_budget: Some(10),
                    last_input_tokens: Some(10),
                    context_window: None,
                },
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .map(projection)
            .unwrap();

        assert_eq!(
            summarizer.seen(),
            vec![vec![
                summary_message("S1"),
                user("second"),
                assistant("second answer"),
            ]]
        );
        assert_eq!(
            projection.superseded,
            vec![SeqRange {
                start: Seq::START,
                end: Seq::from(8),
            }]
        );
        assert_eq!(projection.summarized_through, Some(Seq::from(8)));
        assert_eq!(projection.entries[0].message, summary_message("S2"));
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(Seq::from(11))
        );
    }

    #[tokio::test]
    async fn without_a_summarizer_a_pressured_materialization_fails() {
        let history = History::from_entries(vec![event_entry(1, user("old"))], Some(Seq::START));
        let (_log, reader, _) =
            log_with(vec![Event::TurnStarted, Event::UserMessage(user("old"))]).await;

        let error = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                pressure_request(2),
                PolicyCapabilities {
                    summarizer: None,
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(error, ContextError::Policy { .. }));
    }

    #[tokio::test]
    async fn a_summarizer_failure_becomes_a_policy_error() {
        let history = History::from_entries(vec![event_entry(1, user("old"))], Some(Seq::START));
        let (_log, reader, _) =
            log_with(vec![Event::TurnStarted, Event::UserMessage(user("old"))]).await;
        let summarizer = FakeSummarizer::new(vec![Err(SummarizeError::Failed {
            message: Text::from("boom"),
        })]);
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));

        let error = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                pressure_request(2),
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(error, ContextError::Policy { .. }));
    }

    #[tokio::test]
    async fn overflow_retries_with_the_older_half_dropped() {
        let history = History::from_entries(
            vec![
                event_entry(1, user("one")),
                event_entry(2, assistant("two")),
                event_entry(3, user("three")),
                event_entry(4, assistant("four")),
            ],
            Some(Seq::from(4)),
        );
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("one")),
            Event::AssistantMessage(assistant("two")),
            Event::UserMessage(user("three")),
            Event::AssistantMessage(assistant("four")),
        ])
        .await;
        let summarizer = FakeSummarizer::new(vec![
            Err(SummarizeError::Overflow {
                message: Text::from("too long"),
            }),
            Ok(summary("condensed")),
        ]);
        let handle = SummarizerHandle::new(Arc::clone(&summarizer));

        let projection = SummaryHistoryPolicy
            .materialize(
                &history,
                &reader,
                pressure_request(5),
                PolicyCapabilities {
                    summarizer: Some(&handle),
                    trace_id: "",
                    cancellation: &Cancellation::new(),
                    deadline: None,
                },
            )
            .await
            .map(projection)
            .unwrap();

        assert_eq!(summarizer.seen().len(), 2);
        assert_eq!(summarizer.seen()[1], vec![user("three"), assistant("four")]);
        assert_eq!(projection.superseded[0].end, Seq::from(4));
    }

    #[tokio::test]
    async fn restore_starts_from_the_latest_committed_checkpoint() {
        let (_log, reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::AssistantMessage(assistant("old answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("new question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(
                    Seq::from(3),
                    summary_message("condensed"),
                    "test-model",
                ),
            }),
            Event::AssistantMessage(assistant("new answer")),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
        ])
        .await;

        let projection = SummaryHistoryPolicy
            .restore(&reader, restore_request(10))
            .await
            .unwrap();

        assert_eq!(projection.summarized_through, Some(Seq::from(3)));
        assert_eq!(
            projection.superseded,
            vec![SeqRange {
                start: Seq::START,
                end: Seq::from(3),
            }]
        );
        assert_eq!(projection.appended.len(), 0);
        assert_eq!(projection.usage, Usage::default());
        assert_eq!(projection.entries.len(), 3);
        assert_eq!(
            projection.entries[0].source,
            ProjectedSource::Downstream(seqs[6])
        );
        assert_eq!(projection.entries[0].message, summary_message("condensed"));
        assert_eq!(
            projection.entries[1].source,
            ProjectedSource::Event(seqs[5])
        );
        assert_eq!(projection.entries[1].message, user("new question"));
        assert_eq!(
            projection.entries[2].source,
            ProjectedSource::Event(seqs[7])
        );
        assert_eq!(projection.entries[2].message, assistant("new answer"));
    }

    #[tokio::test]
    async fn restore_falls_back_to_raw_when_the_latest_checkpoint_is_invalid() {
        let (_log, reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::AssistantMessage(assistant("old answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("new question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(3), summary_message("S1"), "m"),
            }),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
            Event::TurnStarted,
            Event::UserMessage(user("latest question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: serde_json::json!({"version": 1, "policy": "summary@v1"}),
            }),
            Event::TurnFinished {
                turn_start: Seq::from(9),
            },
        ])
        .await;

        let projection = SummaryHistoryPolicy
            .restore(&reader, restore_request(13))
            .await
            .unwrap();

        assert_eq!(projection.superseded, Vec::new());
        assert_eq!(projection.summarized_through, None);
        let messages: Vec<_> = projection
            .entries
            .iter()
            .map(|entry| entry.message.clone())
            .collect();
        assert_eq!(
            messages,
            vec![
                user("old question"),
                assistant("old answer"),
                user("new question"),
                user("latest question"),
            ]
        );
        assert_eq!(
            projection.entries[0].source,
            ProjectedSource::Event(seqs[1])
        );
    }

    #[tokio::test]
    async fn restore_ignores_a_checkpoint_in_an_unfinished_turn() {
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::START, summary_message("S1"), "m"),
            }),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("new question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(2), summary_message("S2"), "m"),
            }),
        ])
        .await;

        let projection = SummaryHistoryPolicy
            .restore(&reader, restore_request(8))
            .await
            .unwrap();

        assert_eq!(projection.summarized_through, Some(Seq::START));
        assert_eq!(
            projection.superseded,
            vec![SeqRange {
                start: Seq::START,
                end: Seq::START,
            }]
        );
        assert_eq!(projection.entries.len(), 2);
        assert_eq!(projection.entries[0].message, summary_message("S1"));
        assert_eq!(projection.entries[1].message, user("old question"));
    }

    #[tokio::test]
    async fn restore_ignores_a_checkpoint_in_an_aborted_turn() {
        let (_log, reader, seqs) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("new question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(2), summary_message("condensed"), "m"),
            }),
            Event::TurnAborted {
                turn_start: Seq::from(4),
                category: None,
                reason: None,
            },
        ])
        .await;

        let projection = SummaryHistoryPolicy
            .restore(&reader, restore_request(7))
            .await
            .unwrap();

        assert_eq!(projection.superseded.len(), 0);
        assert_eq!(projection.entries.len(), 1);
        assert_eq!(
            projection.entries[0].source,
            ProjectedSource::Event(seqs[1])
        );
        assert_eq!(projection.entries[0].message, user("old question"));
    }

    #[tokio::test]
    async fn restore_without_a_checkpoint_matches_raw_history() {
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("hello")),
            Event::AssistantMessage(assistant("hi")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
        ])
        .await;

        let summary = SummaryHistoryPolicy
            .restore(&reader, restore_request(5))
            .await
            .unwrap();
        let raw = RawHistoryPolicy
            .restore(&reader, restore_request(5))
            .await
            .unwrap();

        assert_eq!(summary.entries, raw.entries);
        assert_eq!(summary.superseded, raw.superseded);
        assert_eq!(summary.materialized_through, raw.materialized_through);
    }

    #[tokio::test]
    async fn raw_restore_expands_a_compacted_log() {
        let (_log, reader, _) = log_with(vec![
            Event::TurnStarted,
            Event::UserMessage(user("old question")),
            Event::AssistantMessage(assistant("old answer")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("new question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(COMPACTION_KIND),
                payload: checkpoint_payload(Seq::from(3), summary_message("condensed"), "m"),
            }),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
        ])
        .await;

        let projection = RawHistoryPolicy
            .restore(&reader, restore_request(9))
            .await
            .unwrap();

        assert_eq!(projection.entries.len(), 3);
        assert_eq!(projection.entries[0].message, user("old question"));
        assert_eq!(projection.entries[1].message, assistant("old answer"));
        assert_eq!(projection.entries[2].message, user("new question"));
        assert_eq!(projection.superseded.len(), 0);
    }
}
