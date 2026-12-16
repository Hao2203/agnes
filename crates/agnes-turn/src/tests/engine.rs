use super::*;

#[tokio::test]
async fn stall_detection_aborts_a_silent_stream() {
    let provider = StallingProvider::new();
    let tools = ToolRegistry::new(std::iter::empty::<Echo>()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();

    let engine = engine_from(engine_settings(16).with_stall_timeout(Duration::from_millis(20)));
    let context = RequestContext::new();
    let run = engine.run(&provider, &tools, &mut session, &context, None, &prompt);
    let error = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("stall detection should fire")
        .expect_err("a silent stream should fail");
    assert!(matches!(error, TurnError::Stalled { after_ms: 20, .. }));
}

#[tokio::test]
async fn stall_detection_covers_the_initial_request() {
    let provider = SilentProvider::new();
    let tools = ToolRegistry::new(std::iter::empty::<Echo>()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();

    let engine = engine_from(engine_settings(16).with_stall_timeout(Duration::from_millis(20)));
    let context = RequestContext::new();
    let run = engine.run(&provider, &tools, &mut session, &context, None, &prompt);
    let error = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("the initial request should be timed out")
        .expect_err("a provider that never opens a stream should stall");
    assert!(matches!(error, TurnError::Stalled { after_ms: 20, .. }));
}

#[tokio::test]
async fn progress_resets_the_stall_timer() {
    let provider = ProgressingProvider::new();
    let tools = ToolRegistry::new(std::iter::empty::<Echo>()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();

    let engine = engine_from(engine_settings(16).with_stall_timeout(Duration::from_millis(50)));
    let context = RequestContext::new();
    let run = engine.run(&provider, &tools, &mut session, &context, None, &prompt);
    let result = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("the stream should finish")
        .expect("each gap is shorter than the stall timeout");
    assert_eq!(result.final_text.as_str(), "done");
}

#[tokio::test]
async fn forwards_the_model_override_and_caches_long_system_prompts() {
    let provider = CapturingProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("hi").unwrap();
    let system_text = "s".repeat(2_000);
    let system = Prompt::try_from(system_text.as_str()).unwrap();
    let engine = engine(2).with_model(Some(ModelId::try_from("override").unwrap()));

    engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            Some(&system),
            &prompt,
        )
        .await
        .expect("the capturing provider answers");

    let captured = provider
        .captured
        .lock()
        .expect("the capture is not poisoned");
    assert_eq!(
        captured.model.as_ref().map(ModelId::as_str),
        Some("override")
    );
    assert!(captured.system_cached);
    assert_eq!(captured.system_text.as_deref(), Some(system_text.as_str()));
}

#[tokio::test]
async fn leaves_the_model_unset_without_an_override() {
    let provider = CapturingProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("hi").unwrap();

    engine(2)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .expect("the capturing provider answers");

    let captured = provider
        .captured
        .lock()
        .expect("the capture is not poisoned");
    assert!(captured.model.is_none());
    assert!(captured.system_text.is_none());
}

#[tokio::test]
async fn streams_deltas_and_reports_events_in_order() {
    let provider = StreamingProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine(16);
    let prompt = Prompt::try_from("say hello").unwrap();
    let context = RequestContext::new();

    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        prompt,
    )
    .await;
    let result = outcome.unwrap();

    assert_eq!(result.final_text.as_str(), "hello");
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 1,
            output_tokens: 2,
        }
    );
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::AssistantDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["hel", "lo"]);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Usage { .. }))
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnFinished { .. })
    ));
}

#[tokio::test]
async fn a_plain_turn_truncated_by_max_tokens_fails() {
    let provider = MockProvider::with_responses([CompletionResponse {
        content: vec![ContentBlock::Text {
            text: Text::from("partial"),
        }],
        stop_reason: StopReason::MaxTokens,
        usage: Usage {
            input_tokens: 7,
            output_tokens: 9,
        },
    }]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine(4);
    let prompt = Prompt::try_from("write a lot").unwrap();
    let context = RequestContext::new();

    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        prompt,
    )
    .await;
    let error = outcome.expect_err("a truncated plain answer is not a result");
    match error {
        TurnError::Truncated { usage } => {
            assert_eq!(
                usage,
                Usage {
                    input_tokens: 7,
                    output_tokens: 9,
                }
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(session.history().len(), 0);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnFinished { .. }))
    );
}

#[tokio::test]
async fn the_default_engine_has_no_round_trip_cap() {
    let mut responses: Vec<CompletionResponse> = (0..17)
        .map(|i| tool_use_response(&format!("call_{i}"), "Echo", json!({"value": "hi"})))
        .collect();
    responses.push(text_response("done"));
    let provider = MockProvider::with_responses(responses);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = TurnEngine::new(TurnSettings::builder().max_output(100).build().unwrap());
    let prompt = Prompt::try_from("keep going").unwrap();

    let result = engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .expect("the default engine never gives up on tool round trips");
    assert_eq!(result.final_text.as_str(), "done");
    assert_eq!(result.tool_calls.len(), 17);
}

#[tokio::test]
async fn a_failed_turn_reports_usage_and_rolls_back_history() {
    let provider = FailAfterToolProvider::new();
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine(16);
    let prompt = Prompt::try_from("please echo").unwrap();
    let context = RequestContext::new();

    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        prompt,
    )
    .await;
    let error = outcome.expect_err("the second round trip fails");

    assert!(matches!(
        error,
        TurnError::Provider {
            usage: Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
            ..
        }
    ));
    assert!(session.history().is_empty());
    let stored = stored_events(&session).await;
    assert_eq!(stored.len(), 6);
    assert!(matches!(stored[0].event, Event::TurnStarted));
    assert!(matches!(
        stored.last().unwrap().event,
        Event::TurnAborted {
            category: Some(agnes_history::AbortCategory::Provider),
            ..
        }
    ));
    match &stored.last().unwrap().event {
        Event::TurnAborted { reason, .. } => {
            let reason = reason.as_ref().expect("the abort carries a detail");
            assert!(reason.as_str().contains("connection reset"));
        }
        other => panic!("unexpected last event: {other:?}"),
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolFinished { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnFinished { .. }))
    );
}

#[test]
fn budget_pressure_uses_the_explicit_budget_then_the_window() {
    let engine = TurnEngine::new(TurnSettings::builder().max_output(16).build().unwrap());
    assert_eq!(engine.context_budget(), None);
    assert!(!engine.under_pressure(Some(u64::MAX)));

    let engine = TurnEngine::new(
        TurnSettings::builder()
            .max_output(16)
            .with_context_window(100)
            .build()
            .unwrap(),
    );
    assert_eq!(engine.context_budget(), Some(84));
    assert!(!engine.under_pressure(Some(83)));
    assert!(engine.under_pressure(Some(84)));

    let engine = TurnEngine::new(
        TurnSettings::builder()
            .max_output(16)
            .with_context_budget(50)
            .build()
            .unwrap(),
    );
    assert_eq!(engine.context_budget(), Some(50));
    assert!(!engine.under_pressure(Some(49)));
    assert!(engine.under_pressure(Some(50)));
}

#[tokio::test]
async fn a_successful_turn_appends_a_contiguous_fact_sequence() {
    let provider = MockProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("hello").unwrap();

    engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    let stored = stored_events(&session).await;
    assert_eq!(stored.len(), 5);
    assert_eq!(
        stored.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![
            Seq::START,
            Seq::from(2),
            Seq::from(3),
            Seq::from(4),
            Seq::from(5)
        ]
    );
    assert!(matches!(stored[0].event, Event::TurnStarted));
    assert!(matches!(stored[1].event, Event::UserMessage(_)));
    assert!(matches!(stored[2].event, Event::AssistantMessage(_)));
    assert!(matches!(stored[3].event, Event::Downstream(_)));
    match stored[4].event {
        Event::TurnFinished { turn_start } => assert_eq!(turn_start, stored[0].seq),
        ref other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(session.history().materialized_through(), Some(Seq::from(5)));
}

#[tokio::test]
async fn records_one_usage_downstream_event_per_provider_response() {
    let mut first = text_response("working");
    first.usage = Usage {
        input_tokens: 42,
        output_tokens: 7,
    };
    let provider = MockProvider::with_responses([first]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("hello").unwrap();

    engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    let stored = stored_events(&session).await;
    let Event::Downstream(ref usage) = stored[3].event else {
        panic!("expected a usage downstream event, got {:?}", stored[3]);
    };
    assert_eq!(usage.kind.as_str(), USAGE_KIND);
    let payload: UsagePayload = serde_json::from_value(usage.payload.clone()).unwrap();
    assert_eq!(
        payload,
        UsagePayload {
            input_tokens: 42,
            output_tokens: 7,
            model: Text::from(provider.model().as_str()),
        }
    );
    assert_eq!(session.last_input_tokens(), Some(42));
}

#[tokio::test]
async fn budget_pressure_compacts_before_the_next_provider_call() {
    let mut tool_use = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
    tool_use.usage = Usage {
        input_tokens: 60,
        output_tokens: 5,
    };
    let mut final_response = text_response("done");
    final_response.usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
    };
    let provider = CompactingProvider::new(vec![
        text_response("first answer"),
        tool_use,
        final_response,
    ]);
    let summarizer = summarizer_for(&provider);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        builder(128)
            .with_context_budget(50)
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer),
    );

    engine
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
    let context = RequestContext::new();
    let (events, outcome) = collect_stream(
        engine,
        provider.clone(),
        tools,
        &mut session,
        &context,
        Prompt::try_from("second").unwrap(),
    )
    .await;
    let result = outcome.unwrap();

    assert_eq!(provider.summary_calls(), 1);
    assert_eq!(
        provider.summarized(),
        vec![vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: Text::from("first"),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: Text::from("first answer"),
                }],
            },
        ]]
    );
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 72,
            output_tokens: 8,
        }
    );
    assert_eq!(session.last_input_tokens(), Some(10));
    assert_eq!(session.history().summarized_through(), Some(Seq::from(3)));
    let stored = stored_events(&session).await;
    let checkpoint = checkpoint_from_log(&stored);
    assert_eq!(checkpoint.trigger.as_str(), "budget_pressure");
    assert_eq!(checkpoint.usage.input_tokens, 2);
    assert_eq!(
        checkpoint.messages[0],
        session.history().entries()[0].message
    );
    assert_eq!(
        session.history().entries()[0].message.content[0],
        ContentBlock::Text {
            text: Text::from("[conversation summary]\ncondensed history"),
        }
    );
    assert_eq!(compaction_counts(&events), (1, 1));
}

#[tokio::test]
async fn a_live_session_keeps_its_compaction_on_later_turns() {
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
    for prompt in ["first", "second", "third"] {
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
    assert_eq!(
        session.history().entries()[0].message.content[0],
        ContentBlock::Text {
            text: Text::from("[conversation summary]\ncondensed history"),
        }
    );
    assert_eq!(session.history().summarized_through(), Some(Seq::from(3)));
    let text = session
        .history()
        .messages()
        .iter()
        .filter_map(|message| match message.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!text.contains(&"first".to_owned()));
    assert!(text.contains(&"third".to_owned()));
}

#[tokio::test]
async fn a_resumed_summary_session_does_not_summarize_again() {
    let mut tool_use = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
    tool_use.usage = Usage {
        input_tokens: 60,
        output_tokens: 5,
    };
    let provider = CompactingProvider::new(vec![
        text_response("first answer"),
        tool_use,
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        builder(128)
            .with_context_budget(50)
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider)),
    );
    engine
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
    engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("second").unwrap(),
        )
        .await
        .unwrap();

    let stored = stored_events(&session).await;
    let log = InMemoryEventLog::new();
    for stored in &stored {
        log.append(stored.event.clone()).await.unwrap();
    }

    let resumed = TurnSession::resume(
        EventReaderHandle::new(log.clone()),
        EventWriterHandle::new(log.clone()),
        HistoryPolicyHandle::new(SummaryHistoryPolicy),
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.history().entries()[0].message.content[0],
        ContentBlock::Text {
            text: Text::from("[conversation summary]\ncondensed history"),
        }
    );
    assert_eq!(provider.summary_calls(), 1);

    let raw = TurnSession::resume(
        EventReaderHandle::new(log.clone()),
        EventWriterHandle::new(log),
        HistoryPolicyHandle::new(RawHistoryPolicy),
    )
    .await
    .unwrap();
    assert_eq!(
        raw.history().entries()[0].message.content[0],
        ContentBlock::Text {
            text: Text::from("first"),
        }
    );
    let raw_messages = raw
        .history()
        .messages()
        .iter()
        .filter_map(|message| match message.content.first() {
            Some(ContentBlock::Text { text }) => Some(text.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(raw_messages.contains(&"first answer".to_owned()));
}

#[tokio::test]
async fn a_checkpoint_in_an_aborted_turn_is_ignored_on_restore() {
    let mut tool_use = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
    tool_use.usage = Usage {
        input_tokens: 60,
        output_tokens: 5,
    };
    let provider = CompactingProvider::failing_after(vec![text_response("first answer"), tool_use]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let engine = engine_from(
        builder(128)
            .with_context_budget(50)
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider)),
    );
    engine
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
    let error = engine
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("second").unwrap(),
        )
        .await
        .expect_err("the second turn fails after compacting");
    assert!(matches!(error, TurnError::Provider { .. }));
    assert_eq!(provider.summary_calls(), 1);

    let stored = stored_events(&session).await;
    let log = InMemoryEventLog::new();
    for stored in &stored {
        log.append(stored.event.clone()).await.unwrap();
    }
    let resumed = TurnSession::resume(
        EventReaderHandle::new(log.clone()),
        EventWriterHandle::new(log),
        HistoryPolicyHandle::new(SummaryHistoryPolicy),
    )
    .await
    .unwrap();

    assert_eq!(provider.summary_calls(), 1);
    assert_eq!(resumed.history().len(), 2);
    assert_eq!(
        resumed.history().entries()[0].message.content[0],
        ContentBlock::Text {
            text: Text::from("first"),
        }
    );
}

struct FailingWriter;

impl EventWriter for FailingWriter {
    fn append(
        &self,
        _event: Event,
    ) -> impl std::future::Future<Output = Result<Seq, EventLogError>> + Send {
        std::future::ready(Err(EventLogError::Unavailable {
            message: Text::from("offline"),
        }))
    }

    fn flush(&self) -> impl std::future::Future<Output = Result<(), EventLogError>> + Send {
        std::future::ready(Ok(()))
    }
}

#[derive(Clone)]
struct FlakyFlushLog {
    log: InMemoryEventLog,
    flushes: Arc<AtomicUsize>,
    fail_after: usize,
}

impl EventWriter for FlakyFlushLog {
    async fn append(&self, event: Event) -> Result<Seq, EventLogError> {
        self.log.append(event).await
    }

    async fn flush(&self) -> Result<(), EventLogError> {
        let failed = self.flushes.fetch_add(1, Ordering::SeqCst) == self.fail_after;
        if failed {
            return Err(EventLogError::Unavailable {
                message: Text::from("flush failed"),
            });
        }
        self.log.flush().await
    }
}

#[tokio::test]
async fn a_failed_finish_flush_does_not_append_an_abort() {
    let log = InMemoryEventLog::new();
    let writer = FlakyFlushLog {
        log: log.clone(),
        flushes: Arc::new(AtomicUsize::new(0)),
        fail_after: 0,
    };
    let mut session = TurnSession::new(EventReaderHandle::new(log), EventWriterHandle::new(writer));
    let provider = MockProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let prompt = Prompt::try_from("hello").unwrap();

    let error = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .expect_err("the finish flush fails");

    assert!(matches!(error, TurnError::Store { .. }));
    let stored = stored_events(&session).await;
    assert!(matches!(
        stored.last().unwrap().event,
        Event::TurnFinished { .. }
    ));
    assert!(
        !stored
            .iter()
            .any(|event| matches!(event.event, Event::TurnAborted { .. }))
    );

    // The finish fact is in the log, so recovery materializes the turn.
    session
        .reload(&HistoryPolicyHandle::new(RawHistoryPolicy))
        .await
        .unwrap();
    assert_eq!(session.history().len(), 2);
}

#[tokio::test]
async fn a_store_failure_is_reported_and_leaves_the_read_model_unchanged() {
    let provider = MockProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let reader = EventReaderHandle::new(InMemoryEventLog::new());
    let mut session = TurnSession::new(reader, EventWriterHandle::new(FailingWriter));
    let prompt = Prompt::try_from("hello").unwrap();
    let engine = engine(16);
    let context = RequestContext::new();

    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        prompt,
    )
    .await;
    let error = outcome.expect_err("the log is unavailable");

    assert!(matches!(error, TurnError::Store { .. }));
    assert!(session.history().is_empty());
    assert_eq!(events, []);
}

#[tokio::test]
async fn the_registry_policy_denies_a_mutating_tool_by_default() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Mutate", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Mutating]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("mutate").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert!(result.tool_calls[0].is_error);
    assert!(
        result.tool_calls[0]
            .output
            .as_str()
            .contains("not allowed by the default policy")
    );
}

#[tokio::test]
async fn a_registry_policy_can_allow_a_mutating_tool() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let policy = RecordingPolicy {
        decision: Approval::Allow,
        seen: Arc::clone(&seen),
    };
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Mutate", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::with_policy([Mutating], Arc::new(policy)).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("mutate").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert!(!result.tool_calls[0].is_error);
    assert_eq!(result.tool_calls[0].output.as_str(), "ran");
    assert_eq!(
        seen.lock().expect("the policy is not poisoned").as_slice(),
        ["Mutate"]
    );
}

#[tokio::test]
async fn reports_a_denial_to_the_model() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let policy = RecordingPolicy {
        decision: Approval::Deny(Text::from("not on this project")),
        seen,
    };
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Mutate", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::with_policy([Mutating], Arc::new(policy)).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("mutate").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert!(result.tool_calls[0].is_error);
    assert_eq!(
        result.tool_calls[0].output.as_str(),
        "permission denied: not on this project"
    );
}

#[tokio::test]
async fn tools_see_the_request_context() {
    let seen = Arc::new(Mutex::new(None));
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Context", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([ContextTool(Arc::clone(&seen))]).unwrap();
    let mut session = TurnSession::in_memory();
    let context = agnes_runtime::RequestContext::new().with_trace_id("trace-1");
    let prompt = Prompt::try_from("record the trace").unwrap();

    engine(4)
        .run(&provider, &tools, &mut session, &context, None, &prompt)
        .await
        .unwrap();

    assert_eq!(
        seen.lock()
            .expect("the recording is not poisoned")
            .as_deref(),
        Some("trace-1")
    );
}

#[tokio::test]
async fn deadline_aborts_and_rolls_back() {
    let provider = SilentProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();
    let context = RequestContext::new().with_deadline(Instant::now() + Duration::from_millis(20));

    let error = engine(4)
        .run(&provider, &tools, &mut session, &context, None, &prompt)
        .await
        .expect_err("the deadline aborts the turn");

    assert!(matches!(error, TurnError::DeadlineExceeded { .. }));
    assert!(session.history().is_empty());
}

#[tokio::test]
async fn cancellation_aborts_and_rolls_back() {
    let cancellation = Cancellation::new();
    let signal = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        signal.cancel();
    });
    let provider = SilentProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();
    let context = RequestContext::new().with_cancellation(cancellation);

    let error = engine(4)
        .run(&provider, &tools, &mut session, &context, None, &prompt)
        .await
        .expect_err("cancellation aborts the turn");

    assert!(matches!(error, TurnError::Cancelled { .. }));
    assert!(session.history().is_empty());
}

#[tokio::test]
async fn cancellation_ends_the_stream_with_an_error() {
    let cancellation = Cancellation::new();
    let signal = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        signal.cancel();
    });
    let provider = SilentProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("say something").unwrap();
    let context = RequestContext::new().with_cancellation(cancellation);
    let engine = engine(4);

    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        prompt,
    )
    .await;

    // Cancellation is not an event: it is the stream's terminal error.
    assert!(matches!(outcome, Err(TurnError::Cancelled { .. })));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnFinished { .. }))
    );
}

#[tokio::test]
async fn tool_timeout_becomes_a_tool_result_and_the_turn_continues() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Slow", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([SlowTool]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("run the slow tool").unwrap();

    let result = engine_from(engine_settings(4).with_tool_timeout(Duration::from_millis(10)))
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .expect("the turn continues after a tool timeout");

    assert_eq!(result.final_text.as_str(), "done");
    assert!(result.tool_calls[0].is_error);
    assert!(result.tool_calls[0].output.as_str().contains("timed out"));
}

#[tokio::test]
async fn oversized_tool_output_is_truncated_before_logging() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Large", json!({})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([LargeTool]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("run the large tool").unwrap();

    let result = engine_from(engine_settings(4).with_max_tool_result_bytes(8))
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert!(result.tool_calls[0].truncated);
    assert!(
        result.tool_calls[0]
            .output
            .as_str()
            .contains("[tool output truncated:")
    );
    assert!(session.history().messages().iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { content, .. }
                    if content.as_str().contains("[tool output truncated:"))
        })
    }));
}

#[tokio::test]
async fn token_budget_fails_the_turn() {
    let provider = MockProvider::with_responses([CompletionResponse {
        content: vec![ContentBlock::Text {
            text: Text::from("done"),
        }],
        stop_reason: StopReason::EndTurn,
        usage: Usage {
            input_tokens: 10,
            output_tokens: 0,
        },
    }]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("spend tokens").unwrap();

    let error = engine_from(engine_settings(4).with_turn_budget(TurnBudget {
        max_total_tokens: Some(5),
        max_tool_calls: None,
    }))
    .run(
        &provider,
        &tools,
        &mut session,
        &RequestContext::new(),
        None,
        &prompt,
    )
    .await
    .expect_err("the token budget is exhausted");

    assert!(matches!(
        error,
        TurnError::BudgetExceeded {
            limit: BudgetLimit::Tokens,
            ..
        }
    ));
    assert!(session.history().is_empty());
}

#[tokio::test]
async fn tool_call_budget_is_checked_after_each_call() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        tool_use_response("call_2", "Echo", json!({"value": "b"})),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("keep calling tools").unwrap();

    let error = engine_from(engine_settings(4).with_turn_budget(TurnBudget {
        max_total_tokens: None,
        max_tool_calls: Some(1),
    }))
    .run(
        &provider,
        &tools,
        &mut session,
        &RequestContext::new(),
        None,
        &prompt,
    )
    .await
    .expect_err("the tool-call budget is exhausted");

    assert!(matches!(
        error,
        TurnError::BudgetExceeded {
            limit: BudgetLimit::ToolCalls,
            ..
        }
    ));
}

#[tokio::test]
async fn runs_the_tool_loop_and_returns_final_text() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Echo", json!({"value": "hi"})),
        text_response("done"),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("please echo").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert_eq!(result.final_text.as_str(), "done");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(result.tool_calls.len(), 1);
    assert_eq!(result.tool_calls[0].name.as_str(), "Echo");
    assert_eq!(result.tool_calls[0].output.as_str(), "hi");
    assert!(!result.tool_calls[0].is_error);
    assert_eq!(session.history().len(), 4);
    match &session.history().messages()[2].content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert_eq!(content.as_str(), "hi");
            assert!(!is_error);
        }
        other => panic!("unexpected block: {other:?}"),
    }
}

#[tokio::test]
async fn sums_usage_across_provider_round_trips() {
    let mut first = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
    first.usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
    };
    let mut second = text_response("done");
    second.usage = Usage {
        input_tokens: 5,
        output_tokens: 3,
    };

    let provider = MockProvider::with_responses([first, second]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("please echo").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 15,
            output_tokens: 5,
        }
    );
}

#[tokio::test]
async fn reports_unknown_tools_back_to_the_model() {
    let provider =
        MockProvider::with_responses([tool_use_response("call_1", "Missing", json!({}))]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("call a tool").unwrap();

    let result = engine(16)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .unwrap();

    assert_eq!(result.tool_calls.len(), 1);
    assert!(result.tool_calls[0].is_error);
    assert!(
        result.tool_calls[0]
            .output
            .as_str()
            .contains("unknown tool")
    );
}

struct PacedProvider {
    model: ModelId,
    delays: Arc<Vec<Duration>>,
}

impl PacedProvider {
    fn new(delays: Vec<Duration>) -> Self {
        Self {
            model: ModelId::try_from("paced").expect("the test model id is valid"),
            delays: Arc::new(delays),
        }
    }
}

#[async_trait]
impl Provider for PacedProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Err(ProviderError::Stream {
            message: Text::from("this provider only streams"),
        })
    }

    async fn complete_stream<'a>(
        &'a self,
        _request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let delays = Arc::clone(&self.delays);
        let events = stream::unfold(0_usize, move |index| {
            let delays = Arc::clone(&delays);
            async move {
                let delay = *delays.get(index)?;
                tokio::time::sleep(delay).await;
                let event = if index + 1 == delays.len() {
                    StreamEvent::Finished(CompletionResponse {
                        content: vec![ContentBlock::Text {
                            text: Text::from("done"),
                        }],
                        stop_reason: StopReason::EndTurn,
                        usage: Usage {
                            input_tokens: 1,
                            output_tokens: 2,
                        },
                    })
                } else {
                    StreamEvent::Delta(Text::from("a"))
                };
                Some((Ok(event), index + 1))
            }
        });
        Ok(Box::pin(events))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct CountingProvider {
    model: ModelId,
    calls: Arc<AtomicUsize>,
}

impl CountingProvider {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                model: ModelId::try_from("counting").expect("the test model id is valid"),
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

#[async_trait]
impl Provider for CountingProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Err(ProviderError::Stream {
            message: Text::from("this provider only streams"),
        })
    }

    async fn complete_stream<'a>(
        &'a self,
        _request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let events = stream::pending::<Result<StreamEvent, ProviderError>>();
        Ok(Box::pin(events))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct BurstProvider {
    model: ModelId,
}

#[async_trait]
impl Provider for BurstProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Err(ProviderError::Stream {
            message: Text::from("this provider only streams"),
        })
    }

    async fn complete_stream<'a>(
        &'a self,
        _request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let mut events: Vec<Result<StreamEvent, ProviderError>> = (0..40)
            .map(|_| Ok(StreamEvent::Delta(Text::from("x"))))
            .collect();
        events.push(Ok(StreamEvent::Finished(CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from("done"),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
            },
        })));
        Ok(Box::pin(stream::iter(events)))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn slow_consumer_does_not_trigger_engine_timeouts() {
    let provider = PacedProvider::new(vec![Duration::ZERO, Duration::from_millis(10)]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine_from(
        engine_settings(16)
            .with_stall_timeout(Duration::from_millis(40))
            .with_turn_timeout(Duration::from_millis(50)),
    );
    let mut stream = engine.run_stream(
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("say hello").unwrap(),
        None,
    );

    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(
        first,
        TurnStreamEvent::Event(AgentEvent::AssistantDelta { .. })
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut finished = None;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            TurnStreamEvent::Finished(result) => finished = Some(result),
            TurnStreamEvent::Event(_) => {}
        }
    }
    assert_eq!(finished.unwrap().final_text.as_str(), "done");
}

#[tokio::test]
async fn context_deadline_is_an_active_time_budget() {
    let provider = PacedProvider::new(vec![Duration::ZERO, Duration::from_millis(10)]);
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new().with_deadline(Instant::now() + Duration::from_millis(80));
    let engine = engine(16);
    let mut stream = engine.run_stream(
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("say hello").unwrap(),
        None,
    );

    stream.next().await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut finished = false;
    while let Some(item) = stream.next().await {
        if let TurnStreamEvent::Finished(result) = item.unwrap() {
            assert_eq!(result.final_text.as_str(), "done");
            finished = true;
        }
    }
    assert!(finished);
}

#[tokio::test]
async fn provider_silence_stalls_a_stream_turn() {
    let (provider, _calls) = CountingProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine_from(engine_settings(16).with_stall_timeout(Duration::from_millis(20)));
    let (_, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        Prompt::try_from("silent").unwrap(),
    )
    .await;

    assert!(matches!(outcome, Err(TurnError::Stalled { .. })));
}

#[tokio::test]
async fn stream_drives_only_when_polled() {
    let (provider, calls) = CountingProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine(16);
    let mut stream = engine.run_stream(
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("wait").unwrap(),
        None,
    );

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let polled = tokio::time::timeout(Duration::from_millis(30), stream.next()).await;
    assert!(polled.is_err());
    let after_poll = calls.load(Ordering::SeqCst);
    assert_eq!(after_poll, 1);
    drop(stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), after_poll);
}

#[tokio::test]
async fn backpressure_drains_a_burst_without_losing_events() {
    let provider = BurstProvider {
        model: ModelId::try_from("burst").unwrap(),
    };
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine(16);
    let (events, outcome) = collect_stream(
        engine,
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        Prompt::try_from("burst").unwrap(),
    )
    .await;

    let deltas = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::AssistantDelta { .. }))
        .count();
    assert_eq!(deltas, 40);
    assert_eq!(outcome.unwrap().final_text.as_str(), "done");
}

struct BlockingTool;

#[async_trait]
impl Tool for BlockingTool {
    fn name(&self) -> &'static str {
        "Block"
    }

    fn description(&self) -> &'static str {
        "never returns"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn dropping_a_stream_rolls_back_the_read_model() {
    let provider = MockProvider::with_responses([tool_use_response("call_1", "Block", json!({}))]);
    let tools = ToolRegistry::new([BlockingTool]).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine(16);
    let mut stream = engine.clone().run_stream(
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("go").unwrap(),
        None,
    );

    let mut saw_tool = false;
    while let Some(item) = stream.next().await {
        if let Ok(TurnStreamEvent::Event(AgentEvent::ToolStarted { .. })) = item {
            saw_tool = true;
            break;
        }
    }
    assert!(saw_tool);
    drop(stream);
    assert!(session.history().is_empty());

    let next_provider = MockProvider::new();
    let next_tools = ToolRegistry::new([Echo]).unwrap();
    engine
        .run(
            &next_provider,
            &next_tools,
            &mut session,
            &RequestContext::new(),
            None,
            &Prompt::try_from("again").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(session.history().len(), 2);
}

struct CountingTool(Arc<AtomicUsize>);

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &'static str {
        "Count"
    }

    fn description(&self) -> &'static str {
        "counts its invocations"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Text::from("counted"))
    }
}

struct ToolThenSilentProvider {
    model: ModelId,
    calls: AtomicUsize,
}

impl ToolThenSilentProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("tool-then-silent").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Provider for ToolThenSilentProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(tool_use_response("call_1", "Count", json!({})));
        }
        std::future::pending().await
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn dropping_a_stream_keeps_tool_side_effects() {
    let count = Arc::new(AtomicUsize::new(0));
    let tools = ToolRegistry::new([CountingTool(Arc::clone(&count))]).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine(16);
    let mut stream = engine.run_stream(
        Arc::new(ToolThenSilentProvider::new()),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("go").unwrap(),
        None,
    );

    let mut saw_finished_tool = false;
    while let Some(item) = stream.next().await {
        if matches!(
            item,
            Ok(TurnStreamEvent::Event(AgentEvent::ToolFinished { .. }))
        ) {
            saw_finished_tool = true;
            break;
        }
    }
    assert!(saw_finished_tool);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    drop(stream);
    assert!(session.history().is_empty());
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fatal_error_is_the_final_stream_item() {
    let provider = SilentProvider::new();
    let tools = ToolRegistry::new(Vec::<Echo>::new()).unwrap();
    let mut session = TurnSession::in_memory();
    let context = RequestContext::new();
    let engine = engine_from(engine_settings(16).with_stall_timeout(Duration::from_millis(20)));
    let mut stream = engine.run_stream(
        Arc::new(provider),
        tools,
        &mut session,
        &context,
        None,
        Prompt::try_from("silent").unwrap(),
        None,
    );

    let mut saw_error = false;
    while let Some(item) = stream.next().await {
        assert!(!saw_error, "no item may follow the terminal error");
        match item {
            Err(TurnError::Stalled { .. }) => saw_error = true,
            Err(other) => panic!("unexpected error: {other}"),
            Ok(TurnStreamEvent::Event(_)) => {}
            Ok(TurnStreamEvent::Finished(_)) => panic!("a failed stream must not finish"),
        }
    }
    assert!(saw_error);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn stops_after_the_iteration_cap() {
    let provider = MockProvider::with_responses([
        tool_use_response("call_1", "Echo", json!({"value": "a"})),
        tool_use_response("call_2", "Echo", json!({"value": "b"})),
    ]);
    let tools = ToolRegistry::new([Echo]).unwrap();
    let mut session = TurnSession::in_memory();
    let prompt = Prompt::try_from("loop").unwrap();

    let error = engine(2)
        .run(
            &provider,
            &tools,
            &mut session,
            &RequestContext::new(),
            None,
            &prompt,
        )
        .await
        .expect_err("the turn should hit the iteration cap");
    assert!(matches!(
        error,
        TurnError::TooManyIterations { limit: 2, .. }
    ));
}
