use agnes_message::{ContentBlock, Message, Prompt, Text, ToolId, ToolName};
use agnes_provider::{
    CompletionRequest, CompletionResponse, CompletionStream, MockProvider, ModelId, Provider,
    ProviderError, ProviderKind, StopReason, StreamEvent, Usage,
};

use agnes_runtime::{Cancellation, RequestContext};
use agnes_tool::{
    Approval, ApprovalPolicy, ApprovalRequest, Tool, ToolAccess, ToolError, ToolRegistry,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agnes_history::{
    EntrySource, Event, EventLogError, EventReader, EventReaderHandle, EventStream, EventWriter,
    EventWriterHandle, History, InMemoryEventLog, Seq,
};
use agnes_message::Role;

use crate::downstream::{USAGE_KIND, UsagePayload};

use super::{
    AgentEvent, BudgetLimit, ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeOutcome,
    MaterializeRequest, PolicyCapabilities, ProjectedEntry, ProjectedSource, Projection,
    RawHistoryPolicy, RestoreRequest, SeqRange, SummarizeError, SummarizeRequest, Summarizer,
    SummarizerHandle, Summary, SummaryHistoryPolicy, Trigger, TurnBudget, TurnEngine, TurnError,
    TurnResult, TurnSession, TurnSettings, TurnSettingsBuilder, TurnStreamEvent, drive_turn,
};

async fn collect_stream(
    engine: TurnEngine,
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    session: &mut TurnSession,
    context: &RequestContext,
    prompt: Prompt,
) -> (Vec<AgentEvent>, Result<TurnResult, TurnError>) {
    let mut stream = engine.run_stream(provider, tools, session, context, None, prompt, None);
    let mut events = Vec::new();
    let result = drive_turn(&mut stream, |event| events.push(event)).await;
    (events, result)
}

struct Echo;

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &'static str {
        "Echo"
    }

    fn description(&self) -> &'static str {
        "returns the `value` field"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {"value": {"type": "string"}}})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let value = input.get("value").and_then(Value::as_str).unwrap_or("");
        Ok(Text::from(value))
    }
}

struct Mutating;

#[async_trait]
impl Tool for Mutating {
    fn name(&self) -> &'static str {
        "Mutate"
    }

    fn description(&self) -> &'static str {
        "has side effects"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        Ok(Text::from("ran"))
    }
}

struct ContextTool(Arc<Mutex<Option<String>>>);

struct SlowTool;

#[async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &'static str {
        "Slow"
    }

    fn description(&self) -> &'static str {
        "sleeps for a while"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(Text::from("finished"))
    }
}

struct LargeTool;

#[async_trait]
impl Tool for LargeTool {
    fn name(&self) -> &'static str {
        "Large"
    }

    fn description(&self) -> &'static str {
        "returns a large string"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        Ok(Text::from("0123456789abcdefghijklmn"))
    }
}

#[async_trait]
impl Tool for ContextTool {
    fn name(&self) -> &'static str {
        "Context"
    }

    fn description(&self) -> &'static str {
        "records the trace id"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        *self.0.lock().expect("the recording is not poisoned") =
            context.trace_id().map(ToString::to_string);
        Ok(Text::from("done"))
    }
}

struct RecordingPolicy {
    decision: Approval,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ApprovalPolicy for RecordingPolicy {
    async fn decide(&self, _context: &RequestContext, request: ApprovalRequest<'_>) -> Approval {
        self.seen
            .lock()
            .expect("the policy is not poisoned")
            .push(request.tool.to_owned());
        self.decision.clone()
    }
}

fn text_response(value: &str) -> CompletionResponse {
    CompletionResponse {
        content: vec![ContentBlock::Text {
            text: Text::from(value),
        }],
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }
}

fn tool_use_response(id: &str, name: &str, input: Value) -> CompletionResponse {
    CompletionResponse {
        content: vec![ContentBlock::ToolUse {
            id: ToolId::try_from(id).unwrap(),
            name: ToolName::try_from(name).unwrap(),
            input,
        }],
        stop_reason: StopReason::ToolUse,
        usage: Usage::default(),
    }
}

fn builder(max_output: u32) -> TurnSettingsBuilder {
    TurnSettings::builder().max_output(max_output)
}

fn engine_from(settings: TurnSettingsBuilder) -> TurnEngine {
    TurnEngine::new(settings.build().unwrap())
}

fn engine(max_iterations: usize) -> TurnEngine {
    engine_from(builder(100).with_max_iterations(max_iterations))
}

fn engine_settings(max_iterations: usize) -> TurnSettingsBuilder {
    builder(100).with_max_iterations(max_iterations)
}

async fn stored_events(session: &TurnSession) -> Vec<agnes_history::StoredEvent> {
    let mut stream = session.reader().stream_from(Seq::ZERO).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    events
}

#[derive(Default)]
struct CapturedRequest {
    model: Option<ModelId>,
    system_text: Option<String>,
    system_cached: bool,
}

struct CapturingProvider {
    model: ModelId,
    captured: Arc<Mutex<CapturedRequest>>,
}

impl CapturingProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("capturing").expect("the test model id is valid"),
            captured: Arc::new(Mutex::new(CapturedRequest::default())),
        }
    }
}

#[async_trait]
impl Provider for CapturingProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let mut captured = self.captured.lock().expect("the capture is not poisoned");
        captured.model = request.model.cloned();
        if let Some(block) = request.system.first() {
            captured.system_text = Some(block.text.to_owned());
            captured.system_cached = block.cache;
        }
        drop(captured);
        Ok(text_response("done"))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct StallingProvider {
    model: ModelId,
}

impl StallingProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("stalling").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for StallingProvider {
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
        let events = stream::iter([Ok::<_, ProviderError>(StreamEvent::Progress)])
            .chain(stream::pending::<Result<StreamEvent, ProviderError>>());
        Ok(Box::pin(events))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct ProgressingProvider {
    model: ModelId,
}

impl ProgressingProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("progressing").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for ProgressingProvider {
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
        let response = text_response("done");
        let events = stream::unfold(0_u8, move |step| {
            let response = response.clone();
            async move {
                match step {
                    0..=2 => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Some((Ok::<_, ProviderError>(StreamEvent::Progress), step + 1))
                    }
                    3 => Some((Ok(StreamEvent::Finished(response)), 4)),
                    _ => None,
                }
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

struct StreamingProvider {
    model: ModelId,
}

impl StreamingProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("streaming").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for StreamingProvider {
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
        let response = CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from("hello"),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
            },
        };
        let events = stream::iter([
            Ok(StreamEvent::Delta(Text::from("hel"))),
            Ok(StreamEvent::Delta(Text::from("lo"))),
            Ok(StreamEvent::Finished(response)),
        ]);
        Ok(Box::pin(events))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct FailAfterToolProvider {
    model: ModelId,
    calls: AtomicUsize,
}

impl FailAfterToolProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("failing").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Provider for FailAfterToolProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            let mut response = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
            response.usage = Usage {
                input_tokens: 10,
                output_tokens: 2,
            };
            return Ok(response);
        }
        Err(ProviderError::Transport {
            source: Box::new(std::io::Error::other("connection reset")),
        })
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct SilentProvider {
    model: ModelId,
}

impl SilentProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("silent").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for SilentProvider {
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
        std::future::pending().await
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct CompactingProvider {
    model: ModelId,
    responses: Mutex<std::collections::VecDeque<CompletionResponse>>,
    fail_when_empty: bool,
    summary_calls: AtomicUsize,
    summarized: Mutex<Vec<Vec<Message>>>,
}

impl CompactingProvider {
    fn new(responses: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            model: ModelId::try_from("compact-test").unwrap(),
            responses: Mutex::new(responses.into()),
            fail_when_empty: false,
            summary_calls: AtomicUsize::new(0),
            summarized: Mutex::new(Vec::new()),
        })
    }

    fn failing_after(responses: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            model: ModelId::try_from("compact-test").unwrap(),
            responses: Mutex::new(responses.into()),
            fail_when_empty: true,
            summary_calls: AtomicUsize::new(0),
            summarized: Mutex::new(Vec::new()),
        })
    }

    fn summary_calls(&self) -> usize {
        self.summary_calls.load(Ordering::SeqCst)
    }

    fn summarized(&self) -> Vec<Vec<Message>> {
        self.summarized.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for CompactingProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let is_summary = request
            .system
            .iter()
            .any(|block| block.text.starts_with("Summarize the conversation"));
        if is_summary {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
            self.summarized
                .lock()
                .unwrap()
                .push(request.messages.as_slice().to_vec());
            return Ok(CompletionResponse {
                content: vec![ContentBlock::Text {
                    text: Text::from("condensed history"),
                }],
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 2,
                    output_tokens: 1,
                },
            });
        }
        match self.responses.lock().unwrap().pop_front() {
            Some(response) => Ok(response),
            None if self.fail_when_empty => Err(ProviderError::Transport {
                source: Box::new(std::io::Error::other("offline")),
            }),
            None => panic!("the provider ran out of scripted responses"),
        }
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

fn compaction_counts(events: &[AgentEvent]) -> (usize, usize) {
    let started = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::CompactionStarted { .. }))
        .count();
    let finished = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::CompactionFinished { .. }))
        .count();
    (started, finished)
}

fn checkpoint_from_log(stored: &[agnes_history::StoredEvent]) -> crate::CompactionCheckpoint {
    stored
        .iter()
        .find_map(|stored| match &stored.event {
            Event::Downstream(downstream) if downstream.kind.as_str() == crate::COMPACTION_KIND => {
                Some(
                    serde_json::from_value::<crate::CompactionCheckpoint>(
                        downstream.payload.clone(),
                    )
                    .unwrap(),
                )
            }
            _ => None,
        })
        .expect("the turn wrote a compaction checkpoint")
}

fn summarizer_for(provider: &Arc<CompactingProvider>) -> crate::SummarizerHandle {
    crate::SummarizerHandle::new(crate::ProviderSummarizer::new(Arc::clone(provider)))
}

mod engine;
mod policy;
