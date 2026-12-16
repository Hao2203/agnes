use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agnes_agent::{
    AgentConfig, AllowAll, ContentBlock, KernelAgentFactory, Prompt, RequestContext, Role, Text,
    Tool, ToolAccess, ToolError,
};
use agnes_provider::{
    CompletionRequest, CompletionResponse, CompletionStream, ModelId, Provider, ProviderError,
    ProviderFactory, ProviderKind, StopReason, StreamEvent, Usage,
};
use agnes_workflow::{
    AgentCallError, AgentOpts, AgentStatus, TurnError, WorkflowContext, WorkflowError,
    WorkflowEvent, WorkflowLimits,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

fn config() -> AgentConfig {
    AgentConfig::builder()
        .build()
        .expect("the test spec is valid")
}

fn workflow(provider: Arc<dyn Provider>, limits: WorkflowLimits) -> WorkflowContext {
    WorkflowContext::new(provider, config(), limits)
}

fn echo_context(limits: WorkflowLimits) -> WorkflowContext {
    workflow(Arc::new(EchoProvider::new()), limits)
}

fn prompt(value: &str) -> Prompt {
    Prompt::try_from(value).expect("the test prompt is valid")
}

struct EchoProvider {
    model: ModelId,
    usage: Usage,
}

impl EchoProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("echo").expect("the test model id is valid"),
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
            },
        }
    }
}

#[async_trait]
impl Provider for EchoProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let value = prompt_text(&request);
        if value == "fail" {
            return Err(ProviderError::Transport {
                source: Box::new(std::io::Error::other("boom")),
            });
        }
        Ok(text_response(value, self.usage))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct WeatherProvider {
    model: ModelId,
}

impl WeatherProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("weather").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for WeatherProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(text_response(
            r#"{"city":"Paris"}"#,
            Usage {
                input_tokens: 5,
                output_tokens: 2,
            },
        ))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct SlowProvider {
    model: ModelId,
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl SlowProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("slow").expect("the test model id is valid"),
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for SlowProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let current = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.current.fetch_sub(1, Ordering::SeqCst);
        Ok(text_response(prompt_text(&request), Usage::default()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct GateProvider {
    model: ModelId,
    usage: Usage,
    started: Notify,
    release: Notify,
}

impl GateProvider {
    fn new() -> Self {
        Self::with_usage(Usage::default())
    }

    fn with_usage(usage: Usage) -> Self {
        Self {
            model: ModelId::try_from("gate").expect("the test model id is valid"),
            usage,
            started: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait]
impl Provider for GateProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(text_response(prompt_text(&request), self.usage))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct CountingIter {
    next: usize,
    end: usize,
    pulled: Arc<AtomicUsize>,
}

impl Iterator for CountingIter {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        self.pulled.fetch_add(1, Ordering::SeqCst);
        let value = self.next;
        self.next += 1;
        Some(value)
    }
}

struct FlakyProvider {
    model: ModelId,
    remaining_failures: AtomicUsize,
    calls: AtomicUsize,
    success_text: Option<String>,
}

impl FlakyProvider {
    fn new(failures: usize) -> Self {
        Self::returning(failures, None)
    }

    fn returning(failures: usize, success_text: Option<&str>) -> Self {
        Self {
            model: ModelId::try_from("flaky").expect("the test model id is valid"),
            remaining_failures: AtomicUsize::new(failures),
            calls: AtomicUsize::new(0),
            success_text: success_text.map(str::to_owned),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for FlakyProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.remaining_failures.load(Ordering::SeqCst) > 0 {
            self.remaining_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ProviderError::Transport {
                source: Box::new(std::io::Error::other("flaky")),
            });
        }
        let value = self
            .success_text
            .clone()
            .unwrap_or_else(|| prompt_text(&request));
        Ok(text_response(value, Usage::default()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct SlowOnceProvider {
    model: ModelId,
    calls: AtomicUsize,
}

impl SlowOnceProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("slow-once").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for SlowOnceProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(text_response(prompt_text(&request), Usage::default()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct RejectProvider {
    model: ModelId,
    calls: AtomicUsize,
}

impl RejectProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("reject").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for RejectProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Status {
            status: 400,
            body: Text::from("bad request"),
            retry_after: None,
        })
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct StallOnceProvider {
    model: ModelId,
    calls: AtomicUsize,
}

impl StallOnceProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("stall-once").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for StallOnceProvider {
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
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let events = stream::iter([Ok::<_, ProviderError>(StreamEvent::Progress)])
                .chain(stream::pending::<Result<StreamEvent, ProviderError>>());
            return Ok(Box::pin(events));
        }
        let response = text_response(prompt_text(&request), Usage::default());
        Ok(Box::pin(stream::iter([Ok::<_, ProviderError>(
            StreamEvent::Finished(response),
        )])))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct SteadyProgressProvider {
    model: ModelId,
}

impl SteadyProgressProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("steady").expect("the test model id is valid"),
        }
    }
}

#[async_trait]
impl Provider for SteadyProgressProvider {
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
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let response = text_response(prompt_text(&request), Usage::default());
        let events = stream::unfold(0_u8, move |step| {
            let response = response.clone();
            async move {
                match step {
                    0..=4 => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Some((Ok::<_, ProviderError>(StreamEvent::Progress), step + 1))
                    }
                    5 => Some((Ok(StreamEvent::Finished(response)), 6)),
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

struct RoutingFactory;

impl ProviderFactory for RoutingFactory {
    fn for_model(&self, model: Option<&ModelId>) -> Arc<dyn Provider> {
        let model = model.cloned().unwrap_or_else(|| {
            ModelId::try_from("default").expect("the default model id is valid")
        });
        Arc::new(NamedProvider { model })
    }
}

struct NamedProvider {
    model: ModelId,
}

#[async_trait]
impl Provider for NamedProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(text_response(self.model.as_str(), Usage::default()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

fn prompt_text(request: &CompletionRequest<'_>) -> String {
    request
        .messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::User)
        .find_map(|message| {
            message.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str().to_owned()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

fn text_response(value: impl Into<String>, usage: Usage) -> CompletionResponse {
    CompletionResponse {
        content: vec![ContentBlock::Text {
            text: Text::from(value.into()),
        }],
        stop_reason: StopReason::EndTurn,
        usage,
    }
}

#[tokio::test]
async fn pipeline_preserves_order_and_isolates_failures() {
    let context = echo_context(WorkflowLimits::default().with_max_attempts(1));
    let results = context
        .pipeline(["one", "fail", "three"], 3, |context, value| async move {
            context.agent(prompt(value), AgentOpts::new()).await
        })
        .await
        .expect("the pipeline itself should succeed");

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].as_ref().expect("one succeeds"), "one");
    assert!(matches!(&results[1], Err(AgentCallError::Turn(_))));
    assert_eq!(results[2].as_ref().expect("three succeeds"), "three");

    let stats = context.stats();
    assert_eq!(stats.agents_started, 3);
    assert_eq!(stats.agents_completed, 2);
    assert_eq!(stats.agents_failed, 1);
    assert_eq!(stats.agents_cancelled, 0);
    assert_eq!(stats.agents_rejected, 0);
    assert_eq!(
        stats.usage,
        Usage {
            input_tokens: 6,
            output_tokens: 4,
        }
    );
}

#[tokio::test]
async fn events_carry_labels_phases_and_statuses() {
    let context = echo_context(WorkflowLimits::default());
    let mut events = context.subscribe();
    let review = context.phase("review");
    review.log("starting");

    let value = review
        .agent(prompt("hi"), AgentOpts::new().with_label("greeter"))
        .await
        .expect("the agent should answer");
    assert_eq!(value, "hi");

    match events.recv().await.expect("the log event is buffered") {
        WorkflowEvent::Log { phase, message } => {
            assert_eq!(phase, ["review"]);
            assert_eq!(message, "starting");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    match events.recv().await.expect("the start event is buffered") {
        WorkflowEvent::AgentStarted { seq, label, phase } => {
            assert_eq!(seq, 1);
            assert_eq!(label, "greeter");
            assert_eq!(phase, ["review"]);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    match events.recv().await.expect("the finish event is buffered") {
        WorkflowEvent::AgentFinished {
            seq,
            label,
            phase,
            status,
            usage,
            error,
            ..
        } => {
            assert_eq!(seq, 1);
            assert_eq!(label, "greeter");
            assert_eq!(phase, ["review"]);
            assert_eq!(status, AgentStatus::Completed);
            assert_eq!(
                usage,
                Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                }
            );
            assert!(error.is_none());
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Weather {
    city: String,
}

#[tokio::test]
async fn agent_as_returns_the_parsed_value() {
    let context = workflow(Arc::new(WeatherProvider::new()), WorkflowLimits::default());
    let weather: Weather = context
        .agent_as(prompt("weather"), AgentOpts::new())
        .await
        .expect("the model should produce valid JSON");

    assert_eq!(
        weather,
        Weather {
            city: "Paris".to_owned(),
        }
    );
    assert_eq!(context.stats().agents_completed, 1);
    assert_eq!(
        context.stats().usage,
        Usage {
            input_tokens: 5,
            output_tokens: 2,
        }
    );
}

#[tokio::test]
async fn transient_failures_are_retried() {
    let provider = Arc::new(FlakyProvider::new(1));
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default().with_retry_base_delay(Duration::from_millis(1)),
    );
    let mut events = context.subscribe();

    let value = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect("the retry should succeed");
    assert_eq!(value, "hi");
    assert_eq!(provider.calls(), 2);

    let stats = context.stats();
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.agents_completed, 1);

    assert!(matches!(
        events.recv().await,
        Ok(WorkflowEvent::AgentStarted { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Ok(WorkflowEvent::AgentRetried { attempt: 1, .. })
    ));
    assert!(matches!(
        events.recv().await,
        Ok(WorkflowEvent::AgentFinished {
            status: AgentStatus::Completed,
            ..
        })
    ));
}

#[tokio::test]
async fn retries_stop_at_the_attempt_limit() {
    let provider = Arc::new(FlakyProvider::new(10));
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_attempts(2)
            .with_retry_base_delay(Duration::from_millis(1)),
    );

    let error = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect_err("all attempts should fail");
    match error {
        AgentCallError::RetriesExhausted {
            attempts, source, ..
        } => {
            assert_eq!(attempts, 2);
            assert!(matches!(
                *source,
                AgentCallError::Turn(TurnError::Provider { .. })
            ));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(provider.calls(), 2);

    let stats = context.stats();
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.agents_failed, 1);
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let provider = Arc::new(RejectProvider::new());
    let context = workflow(provider.clone(), WorkflowLimits::default());

    let error = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect_err("a 400 response is not retryable");
    assert!(matches!(
        error,
        AgentCallError::Turn(TurnError::Provider { .. })
    ));
    assert_eq!(provider.calls(), 1);
    assert_eq!(context.stats().retries, 0);
}

#[tokio::test]
async fn each_attempt_has_a_timeout() {
    let provider = Arc::new(SlowProvider::new());
    let context = workflow(
        provider,
        WorkflowLimits::default()
            .with_max_attempts(1)
            .with_agent_timeout(Duration::from_millis(1)),
    );

    let error = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect_err("the attempt should time out");
    match error {
        AgentCallError::Timeout { after_ms } => assert_eq!(after_ms, 1),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(context.stats().agents_failed, 1);
}

#[tokio::test]
async fn a_timed_out_attempt_is_retried() {
    let provider = Arc::new(SlowOnceProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_attempts(2)
            .with_retry_base_delay(Duration::from_millis(1))
            .with_agent_timeout(Duration::from_millis(1)),
    );

    let value = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect("the second attempt should finish in time");
    assert_eq!(value, "hi");
    assert_eq!(provider.calls(), 2);

    let stats = context.stats();
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.agents_completed, 1);
    assert_eq!(stats.agents_failed, 0);
}

#[tokio::test]
async fn a_stalled_stream_is_retried() {
    let provider = Arc::new(StallOnceProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_attempts(2)
            .with_retry_base_delay(Duration::from_millis(1))
            .with_stall_timeout(Duration::from_millis(10)),
    );

    let value = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect("the second attempt should produce an answer");
    assert_eq!(value, "hi");
    assert_eq!(provider.calls(), 2);

    let stats = context.stats();
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.agents_completed, 1);
}

#[tokio::test]
async fn an_unrecovered_stall_reports_the_stall_error() {
    let provider = Arc::new(StallOnceProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_attempts(1)
            .with_stall_timeout(Duration::from_millis(10)),
    );

    let error = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect_err("the only attempt should stall");
    assert!(matches!(
        error,
        AgentCallError::Turn(TurnError::Stalled { after_ms: 10, .. })
    ));
    assert_eq!(provider.calls(), 1);
    assert_eq!(context.stats().agents_failed, 1);
}

#[tokio::test]
async fn steady_progress_does_not_trip_the_stall_timeout() {
    let provider = Arc::new(SteadyProgressProvider::new());
    let context = workflow(
        provider,
        WorkflowLimits::default()
            .with_max_attempts(1)
            .with_stall_timeout(Duration::from_millis(50)),
    );

    let value = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect("events arrive closer together than the stall timeout");
    assert_eq!(value, "hi");
}

#[tokio::test]
async fn agent_as_retries_transient_failures() {
    let provider = Arc::new(FlakyProvider::returning(1, Some(r#"{"city":"Paris"}"#)));
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default().with_retry_base_delay(Duration::from_millis(1)),
    );

    let weather: Weather = context
        .agent_as(prompt("weather"), AgentOpts::new())
        .await
        .expect("the retry should produce valid output");
    assert_eq!(
        weather,
        Weather {
            city: "Paris".to_owned(),
        }
    );
    assert_eq!(provider.calls(), 2);
    assert_eq!(context.stats().retries, 1);
}

#[tokio::test]
async fn cancellation_interrupts_retry_backoff() {
    let provider = Arc::new(FlakyProvider::new(1));
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default().with_retry_base_delay(Duration::from_secs(60)),
    );
    let mut events = context.subscribe();
    let call = {
        let context = context.clone();
        tokio::spawn(async move { context.agent(prompt("hi"), AgentOpts::new()).await })
    };

    loop {
        match events.recv().await {
            Ok(WorkflowEvent::AgentRetried { .. }) => break,
            Ok(_) => {}
            Err(error) => panic!("event channel failed: {error}"),
        }
    }
    context.cancel();

    let result = call.await.expect("the call task should not panic");
    assert!(matches!(result, Err(AgentCallError::Cancelled)));
    assert_eq!(provider.calls(), 1);
    let stats = context.stats();
    assert_eq!(stats.retries, 0);
    assert_eq!(stats.agents_cancelled, 1);
}

#[tokio::test]
async fn a_factory_can_route_calls_to_models() {
    let context = WorkflowContext::with_factory(
        Arc::new(RoutingFactory),
        Arc::new(KernelAgentFactory::new(config())),
        WorkflowLimits::default(),
    );

    let model = ModelId::try_from("small").expect("the test model id is valid");
    let value = context
        .agent(prompt("hi"), AgentOpts::new().with_model(model))
        .await
        .expect("the routed agent should answer");
    assert_eq!(value, "small");

    let value = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect("the default agent should answer");
    assert_eq!(value, "default");
}

#[tokio::test]
async fn cancelling_an_in_flight_call_drops_it() {
    let provider = Arc::new(GateProvider::new());
    let context = workflow(provider.clone(), WorkflowLimits::default());

    let agent = context.agent(prompt("first"), AgentOpts::new());
    let cancel = async {
        provider.started.notified().await;
        context.cancel();
    };

    let (result, ()) = tokio::join!(agent, cancel);
    assert!(matches!(result, Err(AgentCallError::Cancelled)));

    let stats = context.stats();
    assert_eq!(stats.agents_started, 1);
    assert_eq!(stats.agents_completed, 0);
    assert_eq!(stats.agents_failed, 0);
    assert_eq!(stats.agents_cancelled, 1);
}

#[tokio::test]
async fn cancellation_rejects_new_calls() {
    let context = echo_context(WorkflowLimits::default());
    context.cancel();
    assert!(context.is_cancelled());

    let error = context
        .agent(prompt("hi"), AgentOpts::new())
        .await
        .expect_err("a cancelled run must reject the call");
    assert!(matches!(error, AgentCallError::Cancelled));
    let stats = context.stats();
    assert_eq!(stats.agents_started, 0);
    assert_eq!(stats.agents_cancelled, 1);
}

#[tokio::test]
async fn the_agent_budget_rejects_later_calls() {
    let context = echo_context(WorkflowLimits::default().with_max_agents(1));
    let mut events = context.subscribe();
    context
        .agent(prompt("one"), AgentOpts::new())
        .await
        .expect("the first call fits the budget");

    let error = context
        .agent(prompt("two"), AgentOpts::new())
        .await
        .expect_err("the second call exceeds the budget");
    match error {
        AgentCallError::Workflow(WorkflowError::AgentBudgetExceeded { limit, requested }) => {
            assert_eq!(limit, 1);
            assert_eq!(requested, 2);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let stats = context.stats();
    assert_eq!(stats.agents_started, 1);
    assert_eq!(stats.agents_rejected, 1);

    let mut rejection = None;
    while let Ok(event) = events.try_recv() {
        if let WorkflowEvent::AgentRejected { seq, error, .. } = event {
            rejection = Some((seq, error));
        }
    }
    let (seq, error) = rejection.expect("the rejection is reported as an event");
    assert_eq!(seq, 2);
    assert!(error.contains("AgentBudgetExceeded"));
}

#[tokio::test]
async fn the_token_budget_stops_new_calls() {
    let context = echo_context(WorkflowLimits::default().with_max_total_tokens(5));
    context
        .agent(prompt("one"), AgentOpts::new())
        .await
        .expect("the first call fits the budget");
    assert_eq!(context.stats().total_tokens(), 5);

    let error = context
        .agent(prompt("two"), AgentOpts::new())
        .await
        .expect_err("the budget is exhausted");
    match error {
        AgentCallError::Workflow(WorkflowError::TokenBudgetExceeded { limit, used }) => {
            assert_eq!(limit, 5);
            assert_eq!(used, 5);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(context.stats().agents_rejected, 1);
}

#[tokio::test]
async fn pipeline_enforces_its_limits() {
    let context = echo_context(WorkflowLimits::default().with_max_pipeline_items(2));

    let error = context
        .pipeline(["a", "b", "c"], 2, |context, value| async move {
            context.agent(prompt(value), AgentOpts::new()).await
        })
        .await
        .expect_err("three items exceed the limit");
    match error {
        WorkflowError::TooManyItems { limit, count } => {
            assert_eq!(limit, 2);
            assert_eq!(count, 3);
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let error = context
        .pipeline(["a"], 0, |context, value| async move {
            context.agent(prompt(value), AgentOpts::new()).await
        })
        .await
        .expect_err("zero concurrency is invalid");
    assert!(matches!(error, WorkflowError::InvalidConcurrency));
}

#[tokio::test]
async fn the_semaphore_bounds_in_flight_agents() {
    let provider = Arc::new(SlowProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default().with_max_concurrent_agents(2),
    );

    let results = context
        .pipeline(0..6, 6, |context, value| async move {
            context
                .agent(prompt(&value.to_string()), AgentOpts::new())
                .await
        })
        .await
        .expect("the pipeline itself should succeed");

    assert!(results.iter().all(Result::is_ok));
    assert_eq!(provider.peak(), 2);
}

#[tokio::test]
async fn cancelling_stops_queued_and_running_calls() {
    let provider = Arc::new(GateProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default().with_max_concurrent_agents(1),
    );

    let first = context.agent(prompt("first"), AgentOpts::new());
    let second = context.agent(prompt("second"), AgentOpts::new());
    let cancel = async {
        provider.started.notified().await;
        tokio::task::yield_now().await;
        context.cancel();
    };

    let (first, second, ()) = tokio::join!(first, second, cancel);
    assert!(matches!(first, Err(AgentCallError::Cancelled)));
    assert!(matches!(second, Err(AgentCallError::Cancelled)));

    let stats = context.stats();
    assert_eq!(stats.agents_started, 1);
    assert_eq!(stats.agents_completed, 0);
    assert_eq!(stats.agents_cancelled, 2);
}

#[tokio::test]
async fn a_queued_call_rechecks_the_token_budget() {
    let provider = Arc::new(GateProvider::with_usage(Usage {
        input_tokens: 3,
        output_tokens: 2,
    }));
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_concurrent_agents(1)
            .with_max_total_tokens(5),
    );
    let mut events = context.subscribe();

    let first = context.agent(prompt("first"), AgentOpts::new());
    let second = context.agent(prompt("second"), AgentOpts::new());
    let release = async {
        provider.started.notified().await;
        tokio::task::yield_now().await;
        provider.release.notify_one();
    };

    let (first, second, ()) = tokio::join!(first, second, release);
    assert_eq!(first.expect("the first call completes"), "first");
    match second.expect_err("the queued call is rejected") {
        AgentCallError::Workflow(WorkflowError::TokenBudgetExceeded { limit, used }) => {
            assert_eq!(limit, 5);
            assert_eq!(used, 5);
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let stats = context.stats();
    assert_eq!(stats.total_tokens(), 5);
    assert_eq!(stats.agents_rejected, 1);

    let rejection = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, WorkflowEvent::AgentRejected { .. }));
    match rejection {
        Some(WorkflowEvent::AgentRejected { error, .. }) => {
            assert!(error.contains("TokenBudgetExceeded"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn pipeline_stops_reading_after_the_limit() {
    let context = echo_context(WorkflowLimits::default().with_max_pipeline_items(2));
    let pulled = Arc::new(AtomicUsize::new(0));
    let items = CountingIter {
        next: 0,
        end: 1_000,
        pulled: Arc::clone(&pulled),
    };

    let error = context
        .pipeline(items, 2, |context, value| async move {
            context
                .agent(prompt(&value.to_string()), AgentOpts::new())
                .await
        })
        .await
        .expect_err("the input is too large");

    assert!(matches!(
        error,
        WorkflowError::TooManyItems { limit: 2, count: 3 }
    ));
    assert_eq!(pulled.load(Ordering::SeqCst), 3);
}

struct SideEffectTool;

#[async_trait]
impl Tool for SideEffectTool {
    fn name(&self) -> &'static str {
        "Mutate"
    }

    fn description(&self) -> &'static str {
        "changes state"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        Ok(Text::from("mutated"))
    }
}

struct ReadOnlyTool;

#[async_trait]
impl Tool for ReadOnlyTool {
    fn name(&self) -> &'static str {
        "Peek"
    }

    fn description(&self) -> &'static str {
        "reads state"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
        Ok(Text::from("peeked"))
    }
}

/// Calls `tool` on even calls and fails with a retryable transport error on
/// odd ones, so one attempt is always two provider round trips.
struct ToolThenFailProvider {
    model: ModelId,
    calls: AtomicUsize,
    tool: &'static str,
}

impl ToolThenFailProvider {
    fn new(tool: &'static str) -> Self {
        Self {
            model: ModelId::try_from("tool-then-fail").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
            tool,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for ToolThenFailProvider {
    async fn complete(
        &self,
        _request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call.is_multiple_of(2) {
            let id = format!("call_{call}");
            return Ok(CompletionResponse {
                content: vec![ContentBlock::ToolUse {
                    id: agnes_agent::ToolId::try_from(id.as_str()).expect("the test id is valid"),
                    name: agnes_agent::ToolName::try_from(self.tool)
                        .expect("the test tool name is valid"),
                    input: json!({}),
                }],
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            });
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

fn tool_context(provider: Arc<dyn Provider>, tool: impl Tool + 'static) -> WorkflowContext {
    let config = AgentConfig::builder()
        .with_tools([tool])
        .with_approval_policy(Arc::new(AllowAll))
        .build()
        .expect("the test config is valid");
    WorkflowContext::new(
        provider,
        config,
        WorkflowLimits::default()
            .with_max_attempts(2)
            .with_retry_base_delay(Duration::from_millis(1)),
    )
}

#[tokio::test]
async fn a_side_effect_tool_disables_automatic_retries() {
    let provider = Arc::new(ToolThenFailProvider::new("Mutate"));
    let context = tool_context(provider.clone(), SideEffectTool);

    let error = context
        .agent(prompt("go"), AgentOpts::new())
        .await
        .expect_err("the provider fails after the tool runs");
    assert!(matches!(
        error,
        AgentCallError::Turn(TurnError::Provider { .. })
    ));
    // One attempt: the tool call and the failing round trip. No second
    // attempt, because rerunning the turn could repeat the side effect.
    assert_eq!(provider.calls(), 2);
    assert_eq!(context.stats().retries, 0);
}

#[tokio::test]
async fn any_started_tool_disables_retries() {
    let provider = Arc::new(ToolThenFailProvider::new("Peek"));
    let context = tool_context(provider.clone(), ReadOnlyTool);

    context
        .agent(prompt("go"), AgentOpts::new())
        .await
        .expect_err("the attempt fails after the tool starts");
    // The retry policy is conservative: a read-only tool that started still
    // disables automatic retries, because rerunning may repeat its work.
    assert_eq!(provider.calls(), 2);
    assert_eq!(context.stats().retries, 0);
}

/// Fails retryably on its first call and records the message count of every
/// request so we can check that a retry starts from a fresh session.
struct FreshSessionProvider {
    model: ModelId,
    calls: AtomicUsize,
    seen_message_counts: std::sync::Mutex<Vec<usize>>,
}

impl FreshSessionProvider {
    fn new() -> Self {
        Self {
            model: ModelId::try_from("fresh-session").expect("the test model id is valid"),
            calls: AtomicUsize::new(0),
            seen_message_counts: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn seen_message_counts(&self) -> Vec<usize> {
        self.seen_message_counts
            .lock()
            .expect("the record is not poisoned")
            .clone()
    }
}

#[async_trait]
impl Provider for FreshSessionProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_message_counts
            .lock()
            .expect("the record is not poisoned")
            .push(request.messages.iter().count());
        if call == 0 {
            Err(ProviderError::Transport {
                source: Box::new(std::io::Error::other("connection reset")),
            })
        } else {
            Ok(text_response("done", Usage::default()))
        }
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn subagent_gets_a_fresh_session_per_attempt() {
    let provider = Arc::new(FreshSessionProvider::new());
    let context = workflow(
        provider.clone(),
        WorkflowLimits::default()
            .with_max_attempts(2)
            .with_retry_base_delay(Duration::from_millis(1)),
    );

    let result = context
        .agent(prompt("go"), AgentOpts::new())
        .await
        .expect("the second attempt succeeds");
    assert_eq!(result, "done");
    // Each attempt sees only its own prompt, never the failed attempt's history.
    assert_eq!(provider.seen_message_counts(), vec![1, 1]);
    assert_eq!(context.stats().retries, 1);
}
