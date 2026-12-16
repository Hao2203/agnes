use super::*;

fn projected_source(source: EntrySource) -> ProjectedSource {
    match source {
        EntrySource::Event(seq) => ProjectedSource::Event(seq),
        EntrySource::Downstream(seq) => ProjectedSource::Downstream(seq),
        EntrySource::Summary { compaction } => ProjectedSource::Downstream(compaction),
    }
}

fn projection_from_history(history: &History, latest: Seq) -> Projection {
    Projection {
        entries: history
            .entries()
            .iter()
            .map(|entry| ProjectedEntry {
                source: projected_source(entry.source),
                message: entry.message.clone(),
            })
            .collect(),
        superseded: Vec::new(),
        appended: Vec::new(),
        summarized_through: history.summarized_through(),
        materialized_through: latest,
        usage: Usage::default(),
    }
}

fn is_tool_result(message: &Message) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn custom_tool_result(message: &Message) -> Message {
    Message {
        role: message.role,
        content: message
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => ContentBlock::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: Text::from(format!("projected: {}", content.as_str())),
                    is_error: *is_error,
                },
                other => other.clone(),
            })
            .collect(),
    }
}

async fn current_turn_tool_result_seqs(
    reader: &EventReaderHandle,
    turn_start: Seq,
) -> Result<Vec<Seq>, ContextError> {
    let mut stream = reader
        .stream_from(turn_start)
        .await
        .map_err(ContextError::from)?;
    let mut seqs = Vec::new();
    while let Some(item) = stream.next().await {
        let stored = item.map_err(ContextError::from)?;
        if stored.seq > turn_start && matches!(stored.event, Event::ToolResult(_)) {
            seqs.push(stored.seq);
        }
    }
    Ok(seqs)
}

struct RecordingRequestsPolicy {
    seen: Arc<Mutex<Vec<(Trigger, u32)>>>,
}

impl HistoryPolicy for RecordingRequestsPolicy {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    fn materialize(
        &self,
        _history: &History,
        _reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send {
        self.seen
            .lock()
            .unwrap()
            .push((request.trigger, request.request_index));
        std::future::ready(Ok(MaterializeOutcome::Unchanged))
    }
}

#[tokio::test]
async fn before_request_projection_runs_before_every_round_with_index() {
    let provider = CompactingProvider::new(vec![
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        tool_use_response("call_2", "Echo", json!({"value": "b"})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let first_engine = engine_from(engine_settings(3).with_history_policy(
        HistoryPolicyHandle::new(RecordingRequestsPolicy {
            seen: Arc::clone(&seen),
        }),
    ));

    first_engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("first").unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (Trigger::TurnStart, 0),
            (Trigger::BeforeRequest, 1),
            (Trigger::BeforeRequest, 2),
        ]
    );

    let provider = CompactingProvider::new(vec![
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        tool_use_response("call_2", "Echo", json!({"value": "b"})),
    ]);
    let mut session = TurnSession::in_memory();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let second_engine = engine_from(engine_settings(2).with_history_policy(
        HistoryPolicyHandle::new(RecordingRequestsPolicy {
            seen: Arc::clone(&seen),
        }),
    ));
    let error = second_engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("capped").unwrap(),
        )
        .await
        .expect_err("the turn hits the iteration cap");
    assert!(matches!(
        error,
        TurnError::TooManyIterations { limit: 2, .. }
    ));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(Trigger::TurnStart, 0), (Trigger::BeforeRequest, 1)]
    );
}

#[derive(Clone)]
struct CancelOnToolResult {
    log: InMemoryEventLog,
    cancellation: Cancellation,
}

impl EventReader for CancelOnToolResult {
    async fn stream_from(&self, after: Seq) -> Result<EventStream, EventLogError> {
        self.log.stream_from(after).await
    }

    async fn stream_reverse(&self, before: Option<Seq>) -> Result<EventStream, EventLogError> {
        self.log.stream_reverse(before).await
    }

    async fn latest_seq(&self) -> Result<Seq, EventLogError> {
        self.log.latest_seq().await
    }
}

impl EventWriter for CancelOnToolResult {
    async fn append(&self, event: Event) -> Result<Seq, EventLogError> {
        let is_tool_result = matches!(event, Event::ToolResult(_));
        let seq = self.log.append(event).await?;
        if is_tool_result {
            self.cancellation.cancel();
        }
        Ok(seq)
    }

    async fn flush(&self) -> Result<(), EventLogError> {
        self.log.flush().await
    }
}

#[tokio::test]
async fn cancellation_before_materialization_skips_the_policy() {
    let provider = CompactingProvider::new(vec![
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let cancellation = Cancellation::new();
    let log = InMemoryEventLog::new();
    let cancel_log = CancelOnToolResult {
        log: log.clone(),
        cancellation: cancellation.clone(),
    };
    let mut session = TurnSession::new(
        EventReaderHandle::new(cancel_log.clone()),
        EventWriterHandle::new(cancel_log),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine_from(
        engine_settings(4).with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
            seen: Arc::clone(&seen),
        })),
    );
    let context = RequestContext::new().with_cancellation(cancellation);

    let error = engine
        .run(
            &provider,
            &tools,
            &mut session,
            &context,
            None,
            &Prompt::try_from("prompt").unwrap(),
        )
        .await
        .expect_err("the turn is cancelled before the next request is materialized");

    assert!(matches!(error, TurnError::Cancelled { .. }));
    assert_eq!(*seen.lock().unwrap(), vec![(Trigger::TurnStart, 0)]);
    assert!(session.history().is_empty());
}

#[tokio::test]
async fn expired_turn_timeout_skips_materialization() {
    let provider = CompactingProvider::new(vec![text_response("never")]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine_from(
        engine_settings(4)
            .with_turn_timeout(Duration::ZERO)
            .with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
                seen: Arc::clone(&seen),
            })),
    );

    let error = engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("prompt").unwrap(),
        )
        .await
        .expect_err("the turn deadline is already expired");

    assert!(matches!(error, TurnError::DeadlineExceeded { .. }));
    assert!(seen.lock().unwrap().is_empty());
    assert!(session.history().is_empty());
}

struct DeadlineRecordingPolicy {
    deadline: Arc<Mutex<Option<Instant>>>,
}

impl HistoryPolicy for DeadlineRecordingPolicy {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    fn materialize(
        &self,
        _history: &History,
        _reader: &EventReaderHandle,
        _request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send {
        *self.deadline.lock().unwrap() = capabilities.deadline;
        std::future::ready(Ok(MaterializeOutcome::Unchanged))
    }
}

#[tokio::test]
async fn huge_turn_timeout_still_gives_the_policy_a_deadline() {
    let provider = CompactingProvider::new(vec![text_response("done")]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let deadline = Arc::new(Mutex::new(None));
    let engine = engine_from(
        engine_settings(4)
            .with_turn_timeout(Duration::MAX)
            .with_history_policy(HistoryPolicyHandle::new(DeadlineRecordingPolicy {
                deadline: Arc::clone(&deadline),
            })),
    );

    engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("prompt").unwrap(),
        )
        .await
        .expect("a huge timeout does not overflow the policy deadline");

    assert!(deadline.lock().unwrap().is_some());
}

struct NoopPolicy;

impl HistoryPolicy for NoopPolicy {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    fn materialize(
        &self,
        _history: &History,
        _reader: &EventReaderHandle,
        _request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send {
        std::future::ready(Ok(MaterializeOutcome::Unchanged))
    }
}

struct FixedSummarizer {
    calls: Arc<AtomicUsize>,
    usage: Usage,
}

impl Summarizer for FixedSummarizer {
    fn summarize(
        &self,
        _request: SummarizeRequest<'_>,
    ) -> impl std::future::Future<Output = Result<Summary, SummarizeError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(Summary {
            text: Text::from("fixed summary"),
            model: Text::from("fixed-model"),
            usage: self.usage,
        }))
    }
}

#[tokio::test]
async fn noop_projection_is_not_applied_or_emitted() {
    let mut session = TurnSession::in_memory();
    session.append(Event::TurnStarted).await.unwrap();
    session
        .append(Event::UserMessage(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from("hello"),
            }],
        }))
        .await
        .unwrap();
    let history_before = session.history().clone();
    let latest_before = session.reader().latest_seq().await.unwrap();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let summarizer = SummarizerHandle::new(Arc::new(FixedSummarizer {
        calls: Arc::clone(&summarizer_calls),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 100,
        },
    }));
    let policy = HistoryPolicyHandle::new(NoopPolicy);
    let materialized = session
        .materialize(
            &policy,
            Some(&summarizer),
            MaterializeRequest {
                trigger: Trigger::BeforeRequest,
                turn_start: Seq::START,
                request_index: 1,
                model: "test-model",
                max_output_tokens: 100,
                context_budget: None,
                last_input_tokens: None,
                context_window: None,
            },
            &RequestContext::new(),
            None,
        )
        .await
        .unwrap();

    assert!(materialized.is_none());
    assert_eq!(session.history(), &history_before);
    assert_eq!(session.reader().latest_seq().await.unwrap(), latest_before);
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn noop_policy_turn_writes_no_compaction_facts() {
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let summarizer = SummarizerHandle::new(Arc::new(FixedSummarizer {
        calls: Arc::clone(&summarizer_calls),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 100,
        },
    }));
    let mut response = text_response("done");
    response.usage = Usage {
        input_tokens: 7,
        output_tokens: 3,
    };
    let provider = CompactingProvider::new(vec![response]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut turn_session = TurnSession::in_memory();
    let engine = engine_from(
        engine_settings(4)
            .with_history_policy(HistoryPolicyHandle::new(NoopPolicy))
            .with_summarizer(summarizer),
    );
    let context = RequestContext::new();
    let (events, outcome) = collect_stream(
        engine,
        provider,
        tools,
        &mut turn_session,
        &context,
        Prompt::try_from("hello").unwrap(),
    )
    .await;
    let result = outcome.unwrap();
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 7,
            output_tokens: 3,
        }
    );
    assert_eq!(compaction_counts(&events), (0, 0));
    let usage_events = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::Usage { .. }))
        .count();
    assert_eq!(usage_events, 1);
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);
    let stored = stored_events(&turn_session).await;
    let count = |predicate: &dyn Fn(&Event) -> bool| {
        stored
            .iter()
            .filter(|stored| predicate(&stored.event))
            .count()
    };
    assert_eq!(count(&|event| matches!(event, Event::TurnStarted)), 1);
    assert_eq!(count(&|event| matches!(event, Event::UserMessage(_))), 1);
    assert_eq!(
        count(&|event| matches!(event, Event::AssistantMessage(_))),
        1
    );
    assert_eq!(
        count(&|event| matches!(event, Event::TurnFinished { .. })),
        1
    );
    assert_eq!(
        count(&|event| matches!(
            event,
            Event::Downstream(downstream) if downstream.kind.as_str() == USAGE_KIND
        )),
        1
    );
    assert_eq!(
        count(&|event| matches!(
            event,
            Event::Downstream(downstream)
                if downstream.kind.as_str() == crate::COMPACTION_KIND
        )),
        0
    );
}

#[tokio::test]
async fn compacted_session_does_not_emit_compaction_on_later_request() {
    let mut tool_use = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
    tool_use.usage = Usage {
        input_tokens: 60,
        output_tokens: 5,
    };
    let provider = CompactingProvider::new(vec![
        text_response("first answer"),
        tool_use,
        text_response("done"),
        text_response("third answer"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        builder(128)
            .with_context_budget(50)
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider)),
    );
    for prompt in ["first", "second"] {
        engine
            .run(
                &provider,
                &tools,
                &mut session,
                &RequestContext::new(),
                None,
                &Prompt::try_from(prompt).unwrap(),
            )
            .await
            .unwrap();
    }
    assert_eq!(provider.summary_calls(), 1);
    assert_eq!(session.history().summarized_through(), Some(Seq::from(3)));

    let context = RequestContext::new();
    let (events, outcome) = collect_stream(
        engine,
        provider.clone(),
        tools,
        &mut session,
        &context,
        Prompt::try_from("third").unwrap(),
    )
    .await;
    outcome.unwrap();
    assert_eq!(provider.summary_calls(), 1);
    assert_eq!(compaction_counts(&events), (0, 0));
    let stored = stored_events(&session).await;
    let checkpoints = stored
            .iter()
            .filter(|event| {
                matches!(&event.event, Event::Downstream(downstream) if downstream.kind.as_str() == crate::COMPACTION_KIND)
            })
            .count();
    assert_eq!(checkpoints, 1);
}

struct BeforeRequestUsagePolicy;

impl HistoryPolicy for BeforeRequestUsagePolicy {
    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        if request.trigger != Trigger::BeforeRequest {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let Some(summarizer) = capabilities.summarizer else {
            return Err(ContextError::Policy {
                message: Text::from("missing summarizer"),
            });
        };
        let messages = history.messages();
        let summary = summarizer
            .summarize(SummarizeRequest {
                messages,
                model: request.model,
                max_output_tokens: request.max_output_tokens,
                idempotency_key: "before-request",
            })
            .await
            .map_err(|error| ContextError::Policy {
                message: Text::from(error.to_string()),
            })?;
        let latest = reader.latest_seq().await?;
        let mut projection = projection_from_history(history, latest);
        projection.usage = summary.usage;
        Ok(MaterializeOutcome::Projection(projection))
    }
}

#[tokio::test]
async fn before_request_summary_usage_is_accounted() {
    let mut tool_use = tool_use_response("call_1", "Echo", json!({"value": "a"}));
    tool_use.usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
    };
    let mut final_response = text_response("done");
    final_response.usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
    };
    let provider = CompactingProvider::new(vec![tool_use, final_response]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let summarizer = SummarizerHandle::new(Arc::new(FixedSummarizer {
        calls: Arc::clone(&summarizer_calls),
        usage: Usage {
            input_tokens: 5,
            output_tokens: 2,
        },
    }));
    let mut session = TurnSession::in_memory();
    let first_engine = engine_from(
        engine_settings(4)
            .with_history_policy(HistoryPolicyHandle::new(BeforeRequestUsagePolicy))
            .with_summarizer(summarizer.clone())
            .with_turn_budget(TurnBudget {
                max_total_tokens: Some(100),
                max_tool_calls: None,
            }),
    );
    let context = RequestContext::new();
    let (events, outcome) = collect_stream(
        first_engine,
        provider,
        tools,
        &mut session,
        &context,
        Prompt::try_from("hello").unwrap(),
    )
    .await;
    let result = outcome.unwrap();

    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 7,
            output_tokens: 4,
        }
    );
    assert_eq!(compaction_counts(&events), (0, 0));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Usage { usage }
            if *usage
                == Usage {
                    input_tokens: 5,
                    output_tokens: 2,
                }
    )));
    let stored = stored_events(&session).await;
    let usage_payloads: Vec<UsagePayload> = stored
        .iter()
        .filter_map(|stored| match &stored.event {
            Event::Downstream(downstream) if downstream.kind.as_str() == USAGE_KIND => Some(
                serde_json::from_value(downstream.payload.clone()).expect("usage payload decodes"),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(usage_payloads.len(), 3);
    assert!(usage_payloads.iter().any(|payload| {
        payload.input_tokens == 5
            && payload.output_tokens == 2
            && payload.model.as_str() == "compact-test"
    }));
}

#[tokio::test]
async fn before_request_summary_usage_respects_turn_budget() {
    let mut budget_tool_use = tool_use_response("call_1", "Echo", json!({"value": "a"}));
    budget_tool_use.usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
    };
    let provider = CompactingProvider::new(vec![budget_tool_use, text_response("done")]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let summarizer = SummarizerHandle::new(Arc::new(FixedSummarizer {
        calls: Arc::new(AtomicUsize::new(0)),
        usage: Usage {
            input_tokens: 5,
            output_tokens: 2,
        },
    }));
    let mut session = TurnSession::in_memory();
    let second_engine = engine_from(
        engine_settings(4)
            .with_history_policy(HistoryPolicyHandle::new(BeforeRequestUsagePolicy))
            .with_summarizer(summarizer)
            .with_turn_budget(TurnBudget {
                max_total_tokens: Some(8),
                max_tool_calls: None,
            }),
    );
    let error = second_engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("hello").unwrap(),
        )
        .await
        .expect_err("the summary pushes the turn over budget");
    assert!(matches!(
        error,
        TurnError::BudgetExceeded {
            limit: BudgetLimit::Tokens,
            usage
        } if usage
            == Usage {
                input_tokens: 6,
                output_tokens: 3,
            }
    ));
}

#[derive(Clone, Copy)]
enum RewriteCase {
    DropWithoutSuperseded,
    RewritePrompt,
}

struct CurrentTurnPolicy {
    opt_in: bool,
    case: RewriteCase,
}

impl HistoryPolicy for CurrentTurnPolicy {
    fn rewrites_current_turn(&self) -> bool {
        self.opt_in
    }

    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        if request.trigger != Trigger::BeforeRequest {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let latest = reader.latest_seq().await?;
        let mut projection = projection_from_history(history, latest);
        let prompt_seq = history
            .entries()
            .iter()
            .find_map(|entry| match entry.source {
                EntrySource::Event(seq) if seq > request.turn_start => Some(seq),
                _ => None,
            })
            .expect("the current prompt is in history");
        match self.case {
            RewriteCase::DropWithoutSuperseded => {
                projection
                    .entries
                    .retain(|entry| entry.source == ProjectedSource::Event(prompt_seq));
            }
            RewriteCase::RewritePrompt => {
                let entry = projection
                    .entries
                    .iter_mut()
                    .find(|entry| entry.source == ProjectedSource::Event(prompt_seq))
                    .expect("the prompt entry is present");
                entry.message = Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: Text::from("rewritten prompt"),
                    }],
                };
            }
        }
        Ok(MaterializeOutcome::Projection(projection))
    }
}

#[derive(Clone, Copy)]
enum OptIn {
    No,
    Yes,
}

async fn run_current_turn_policy(case: RewriteCase, opt_in: OptIn) -> TurnError {
    let provider = CompactingProvider::new(vec![tool_use_response(
        "call_1",
        "Echo",
        json!({"value": "x"}),
    )]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        engine_settings(4).with_history_policy(HistoryPolicyHandle::new(CurrentTurnPolicy {
            opt_in: matches!(opt_in, OptIn::Yes),
            case,
        })),
    );
    engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("prompt").unwrap(),
        )
        .await
        .expect_err("the projection is rejected")
}

#[tokio::test]
async fn current_turn_projection_requires_opt_in() {
    let default_error =
        run_current_turn_policy(RewriteCase::DropWithoutSuperseded, OptIn::No).await;
    match default_error {
        TurnError::Context {
            source: ContextError::InvalidProjection { message },
            ..
        } => assert!(
            message.as_str().contains("was dropped"),
            "unexpected error: {message}"
        ),
        other => panic!("unexpected error: {other}"),
    }

    let uncovered_error =
        run_current_turn_policy(RewriteCase::DropWithoutSuperseded, OptIn::Yes).await;
    match uncovered_error {
        TurnError::Context {
            source: ContextError::InvalidProjection { message },
            ..
        } => assert!(
            message.as_str().contains("not covered by superseded"),
            "unexpected error: {message}"
        ),
        other => panic!("unexpected error: {other}"),
    }

    let prompt_error = run_current_turn_policy(RewriteCase::RewritePrompt, OptIn::Yes).await;
    match prompt_error {
        TurnError::Context {
            source: ContextError::InvalidProjection { message },
            ..
        } => assert!(
            message.as_str().contains("current prompt"),
            "unexpected error: {message}"
        ),
        other => panic!("unexpected error: {other}"),
    }
}

struct RewriteToolResultsPolicy;

impl HistoryPolicy for RewriteToolResultsPolicy {
    fn rewrites_current_turn(&self) -> bool {
        true
    }

    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        RawHistoryPolicy.restore(reader, request).await
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        if request.trigger != Trigger::BeforeRequest {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let latest = reader.latest_seq().await?;
        let mut entries = Vec::new();
        let mut appended = Vec::new();
        let mut changed = false;
        for entry in history.entries() {
            match entry.source {
                EntrySource::Event(seq)
                    if seq > request.turn_start && is_tool_result(&entry.message) =>
                {
                    let index = appended.len();
                    appended.push(agnes_history::DownstreamEvent {
                        kind: Text::from("test.tool_projection@v1"),
                        payload: json!({"source_seq": seq.get()}),
                    });
                    entries.push(ProjectedEntry {
                        source: ProjectedSource::Appended(index),
                        message: custom_tool_result(&entry.message),
                    });
                    changed = true;
                }
                _ => entries.push(ProjectedEntry {
                    source: projected_source(entry.source),
                    message: entry.message.clone(),
                }),
            }
        }
        if !changed {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let superseded = current_turn_tool_result_seqs(reader, request.turn_start)
            .await?
            .into_iter()
            .map(|seq| SeqRange {
                start: seq,
                end: seq,
            })
            .collect();
        Ok(MaterializeOutcome::Projection(Projection {
            entries,
            superseded,
            appended,
            summarized_through: history.summarized_through(),
            materialized_through: latest,
            usage: Usage::default(),
        }))
    }
}

#[tokio::test]
async fn custom_policy_can_rewrite_current_turn_tool_results() {
    let provider = CompactingProvider::new(vec![
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        tool_use_response("call_2", "Echo", json!({"value": "b"})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        engine_settings(4).with_history_policy(HistoryPolicyHandle::new(RewriteToolResultsPolicy)),
    );
    let context = RequestContext::new();
    let (events, outcome) = collect_stream(
        engine,
        provider,
        tools,
        &mut session,
        &context,
        Prompt::try_from("prompt").unwrap(),
    )
    .await;
    outcome.unwrap();

    let started: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::CompactionStarted { trigger, .. } => Some(*trigger),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        vec![Trigger::BeforeRequest, Trigger::BeforeRequest]
    );
    let finished: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::CompactionFinished {
                superseded,
                summarized_through,
                ..
            } => Some((superseded.clone(), *summarized_through)),
            _ => None,
        })
        .collect();
    let superseded_counts: Vec<_> = finished
        .iter()
        .map(|(superseded, summarized_through)| {
            assert_eq!(*summarized_through, None);
            superseded.len()
        })
        .collect();
    assert_eq!(superseded_counts, vec![1, 2]);

    let results: Vec<_> = session
        .history()
        .entries()
        .iter()
        .filter(|entry| is_tool_result(&entry.message))
        .collect();
    assert_eq!(results.len(), 2);
    for entry in results {
        assert!(matches!(entry.source, EntrySource::Downstream(_)));
        let ContentBlock::ToolResult { content, .. } = &entry.message.content[0] else {
            panic!("expected a tool result");
        };
        assert!(content.as_str().starts_with("projected: "));
    }
    let stored = stored_events(&session).await;
    let appended = stored
            .iter()
            .filter(|stored| {
                matches!(&stored.event, Event::Downstream(downstream) if downstream.kind.as_str() == "test.tool_projection@v1")
            })
            .count();
    assert_eq!(appended, 2);
}

const CUSTOM_CHECKPOINT_KIND: &str = "test.custom_projection@v1";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CustomReplacement {
    replaced_seq: Seq,
    message: Message,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CustomCheckpoint {
    version: u32,
    superseded: Vec<SeqRange>,
    replacements: Vec<CustomReplacement>,
}

fn parse_custom_checkpoint(payload: &Value, checkpoint_seq: Seq) -> Option<CustomCheckpoint> {
    let checkpoint: CustomCheckpoint = serde_json::from_value(payload.clone()).ok()?;
    if checkpoint.version != 1
        || checkpoint.superseded.is_empty()
        || checkpoint.replacements.is_empty()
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
    for replacement in &checkpoint.replacements {
        if !checkpoint.superseded.iter().any(|range| {
            range.start <= replacement.replaced_seq && replacement.replaced_seq <= range.end
        }) {
            return None;
        }
    }
    Some(checkpoint)
}

struct CustomOpenTurn {
    start: Seq,
    entries: Vec<ProjectedEntry>,
    checkpoint_seen: bool,
    checkpoint: Option<(Seq, CustomCheckpoint)>,
}

enum CustomLatest {
    None,
    Valid(Seq, CustomCheckpoint),
    Invalid,
}

struct CustomScan {
    committed: Vec<ProjectedEntry>,
    latest: CustomLatest,
    last_seq: Seq,
}

async fn scan_custom_log(
    reader: &EventReaderHandle,
    through: Option<Seq>,
    current_turn: Seq,
) -> Result<CustomScan, ContextError> {
    let mut stream = reader
        .stream_from(Seq::ZERO)
        .await
        .map_err(ContextError::from)?;
    let mut committed = Vec::new();
    let mut open: Option<CustomOpenTurn> = None;
    let mut latest = CustomLatest::None;
    let mut last_seq = Seq::ZERO;
    while let Some(item) = stream.next().await {
        let stored = item.map_err(ContextError::from)?;
        if through.is_some_and(|limit| stored.seq > limit) {
            break;
        }
        last_seq = stored.seq;
        match stored.event {
            Event::TurnStarted => {
                open = Some(CustomOpenTurn {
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
                if let Some(turn) = open.take()
                    && turn.start == turn_start
                {
                    committed.extend(turn.entries);
                    if turn.checkpoint_seen {
                        latest = match turn.checkpoint {
                            Some((seq, checkpoint)) => CustomLatest::Valid(seq, checkpoint),
                            None => CustomLatest::Invalid,
                        };
                    }
                }
            }
            Event::TurnAborted { turn_start, .. } => {
                if open.as_ref().is_some_and(|turn| turn.start == turn_start) {
                    open = None;
                }
            }
            Event::Downstream(downstream) => {
                if downstream.kind.as_str() == CUSTOM_CHECKPOINT_KIND
                    && let Some(turn) = &mut open
                {
                    turn.checkpoint_seen = true;
                    turn.checkpoint = parse_custom_checkpoint(&downstream.payload, stored.seq)
                        .map(|parsed| (stored.seq, parsed));
                }
            }
        }
    }
    if let Some(turn) = open
        && turn.start == current_turn
    {
        committed.extend(turn.entries);
    }
    Ok(CustomScan {
        committed,
        latest,
        last_seq,
    })
}

fn rebuild_custom_entries(
    entries: Vec<ProjectedEntry>,
    checkpoint_seq: Seq,
    checkpoint: &CustomCheckpoint,
) -> Option<(Vec<ProjectedEntry>, Vec<SeqRange>)> {
    let mut replacements = checkpoint.replacements.clone();
    let mut rebuilt = Vec::new();
    for entry in entries {
        let ProjectedSource::Event(seq) = entry.source else {
            rebuilt.push(entry);
            continue;
        };
        if let Some(index) = replacements
            .iter()
            .position(|replacement| replacement.replaced_seq == seq)
        {
            let replacement = replacements.remove(index);
            rebuilt.push(ProjectedEntry {
                source: ProjectedSource::Downstream(checkpoint_seq),
                message: replacement.message,
            });
        } else if !checkpoint
            .superseded
            .iter()
            .any(|range| range.start <= seq && seq <= range.end)
        {
            rebuilt.push(entry);
        }
    }
    replacements
        .is_empty()
        .then_some((rebuilt, checkpoint.superseded.clone()))
}

struct CustomCheckpointPolicy;

impl HistoryPolicy for CustomCheckpointPolicy {
    fn rewrites_current_turn(&self) -> bool {
        true
    }

    async fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> Result<Projection, ContextError> {
        let scan = scan_custom_log(reader, request.through, request.turn_start).await?;
        let materialized_through = request
            .through
            .map_or(scan.last_seq, |limit| limit.min(scan.last_seq));
        let rebuilt = match scan.latest {
            CustomLatest::None => Some((scan.committed, Vec::new())),
            CustomLatest::Valid(checkpoint_seq, checkpoint) => {
                rebuild_custom_entries(scan.committed, checkpoint_seq, &checkpoint)
            }
            CustomLatest::Invalid => None,
        };
        let Some((entries, superseded)) = rebuilt else {
            // Fall back to raw; never to an older checkpoint.
            return RawHistoryPolicy.restore(reader, request).await;
        };
        Ok(Projection {
            entries,
            superseded,
            appended: Vec::new(),
            summarized_through: None,
            materialized_through,
            usage: Usage::default(),
        })
    }

    async fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        _capabilities: PolicyCapabilities<'_>,
    ) -> Result<MaterializeOutcome, ContextError> {
        if request.trigger != Trigger::BeforeRequest {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let raw_results: Vec<(Seq, Message)> = history
            .entries()
            .iter()
            .filter_map(|entry| match entry.source {
                EntrySource::Event(seq)
                    if seq > request.turn_start && is_tool_result(&entry.message) =>
                {
                    Some((seq, custom_tool_result(&entry.message)))
                }
                _ => None,
            })
            .collect();
        if raw_results.len() != 1 {
            return Ok(MaterializeOutcome::Unchanged);
        }
        let superseded: Vec<SeqRange> = current_turn_tool_result_seqs(reader, request.turn_start)
            .await?
            .into_iter()
            .map(|seq| SeqRange {
                start: seq,
                end: seq,
            })
            .collect();
        let replacements: Vec<CustomReplacement> = raw_results
            .iter()
            .map(|(seq, message)| CustomReplacement {
                replaced_seq: *seq,
                message: message.clone(),
            })
            .collect();
        let checkpoint = CustomCheckpoint {
            version: 1,
            superseded: superseded.clone(),
            replacements,
        };
        let payload = serde_json::to_value(&checkpoint).map_err(|error| ContextError::Policy {
            message: Text::from(error.to_string()),
        })?;
        let entries = history
            .entries()
            .iter()
            .map(|entry| match entry.source {
                EntrySource::Event(seq)
                    if seq > request.turn_start && is_tool_result(&entry.message) =>
                {
                    ProjectedEntry {
                        source: ProjectedSource::Appended(0),
                        message: custom_tool_result(&entry.message),
                    }
                }
                _ => ProjectedEntry {
                    source: projected_source(entry.source),
                    message: entry.message.clone(),
                },
            })
            .collect();
        let latest = reader.latest_seq().await?;
        Ok(MaterializeOutcome::Projection(Projection {
            entries,
            superseded,
            appended: vec![agnes_history::DownstreamEvent {
                kind: Text::from(CUSTOM_CHECKPOINT_KIND),
                payload,
            }],
            summarized_through: history.summarized_through(),
            materialized_through: latest,
            usage: Usage::default(),
        }))
    }
}

fn custom_payload_parts(superseded: Seq, replaced_seq: Seq, message: Message) -> Value {
    serde_json::to_value(CustomCheckpoint {
        version: 1,
        superseded: vec![SeqRange {
            start: superseded,
            end: superseded,
        }],
        replacements: vec![CustomReplacement {
            replaced_seq,
            message,
        }],
    })
    .unwrap()
}

#[tokio::test]
async fn custom_policy_restores_its_checkpoint_projection() {
    let provider = CompactingProvider::new(vec![
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        engine_settings(4).with_history_policy(HistoryPolicyHandle::new(CustomCheckpointPolicy)),
    );
    engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("prompt").unwrap(),
        )
        .await
        .unwrap();

    let stored = stored_events(&session).await;
    let restored_log = InMemoryEventLog::new();
    for stored in &stored {
        restored_log.append(stored.event.clone()).await.unwrap();
    }
    let restored = TurnSession::resume(
        EventReaderHandle::new(restored_log.clone()),
        EventWriterHandle::new(restored_log),
        HistoryPolicyHandle::new(CustomCheckpointPolicy),
    )
    .await
    .unwrap();

    assert_eq!(restored.history(), session.history());
    assert_eq!(restored.history().summarized_through(), None);
}

async fn resume_custom_texts(events: Vec<Event>) -> Vec<String> {
    let log = InMemoryEventLog::new();
    for event in events {
        log.append(event).await.unwrap();
    }
    let restored = TurnSession::resume(
        EventReaderHandle::new(log.clone()),
        EventWriterHandle::new(log),
        HistoryPolicyHandle::new(CustomCheckpointPolicy),
    )
    .await
    .unwrap();
    restored
        .history()
        .entries()
        .iter()
        .filter_map(|entry| match entry.message.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str().to_owned()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn custom_policy_restore_ignores_unfinished_and_invalid_checkpoints() {
    let user = |text: &str| Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: Text::from(text),
        }],
    };
    assert_eq!(
        resume_custom_texts(vec![
            Event::TurnStarted,
            Event::UserMessage(user("prior")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("aborted")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(CUSTOM_CHECKPOINT_KIND),
                payload: custom_payload_parts(
                    Seq::from(2),
                    Seq::from(2),
                    user("should not appear"),
                ),
            }),
            Event::TurnAborted {
                turn_start: Seq::from(4),
                category: None,
                reason: None,
            },
        ])
        .await,
        vec!["prior"]
    );
    assert_eq!(
        resume_custom_texts(vec![
            Event::TurnStarted,
            Event::UserMessage(user("prior")),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("incomplete")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(CUSTOM_CHECKPOINT_KIND),
                payload: custom_payload_parts(
                    Seq::from(2),
                    Seq::from(2),
                    user("should not appear"),
                ),
            }),
        ])
        .await,
        vec!["prior"]
    );
    assert_eq!(
        resume_custom_texts(vec![
            Event::TurnStarted,
            Event::UserMessage(user("question")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(CUSTOM_CHECKPOINT_KIND),
                payload: custom_payload_parts(Seq::from(2), Seq::from(2), user("summary1")),
            }),
            Event::TurnFinished {
                turn_start: Seq::START,
            },
            Event::TurnStarted,
            Event::UserMessage(user("second")),
            Event::Downstream(agnes_history::DownstreamEvent {
                kind: Text::from(CUSTOM_CHECKPOINT_KIND),
                payload: json!({"version": 99}),
            }),
            Event::TurnFinished {
                turn_start: Seq::from(5),
            },
        ])
        .await,
        vec!["question", "second"]
    );
}
