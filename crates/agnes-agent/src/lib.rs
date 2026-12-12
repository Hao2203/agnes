//! High-level agent assembly: a builder collects a provider, tools, a session,
//! and prompt settings, then [`Agent::run_turn`] drives the tool-use loop.
//!
//! [`Agent::run_turn_as`] drives the same loop while constraining the final
//! answer to a JSON Schema generated from a Rust type.

mod schema;
mod skill_tool;
mod spec;

use std::fmt;
use std::sync::Arc;

use agnes_history::{EventReaderHandle, EventWriterHandle};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

/// Token budget used when [`AgentBuilder::max_output`] is not called.
pub const DEFAULT_MAX_OUTPUT: u32 = 1_024;

/// Configures and builds an [`Agent`].
///
/// A provider is required; there is no default backend. The remaining
/// defaults: no tools, a fresh in-memory session, a 1024-token output budget,
/// and no system prompt.
pub struct AgentBuilder<P> {
    provider: P,
    spec: AgentSpecBuilder,
    override_spec: Option<AgentSpec>,
    session: Option<TurnSession>,
    event_store: Option<(EventReaderHandle, EventWriterHandle)>,
    history_policy: Option<HistoryPolicyHandle>,
    summarizer: Option<SummarizerHandle>,
}

impl<P> fmt::Debug for AgentBuilder<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentBuilder")
            .field("spec", &self.spec)
            .field("has_spec_override", &self.override_spec.is_some())
            .field("has_session", &self.session.is_some())
            .field("has_event_store", &self.event_store.is_some())
            .finish_non_exhaustive()
    }
}

impl<P: Provider> AgentBuilder<P> {
    /// Creates a builder around an already constructed provider.
    ///
    /// The provider may be a concrete type, an erased `Box<dyn Provider>`, an
    /// `Arc<dyn Provider>`, or `ProviderBackend` from `agnes-provider` when the
    /// backend is chosen at runtime.
    #[must_use]
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            spec: AgentSpecBuilder::new(),
            override_spec: None,
            session: None,
            event_store: None,
            history_policy: None,
            summarizer: None,
        }
    }

    /// Uses an already built [`AgentSpec`] instead of the builder's own
    /// configuration.
    ///
    /// Call this last: it replaces every tool, skill, prompt, and limit set
    /// through this builder. [`AgentBuilder::with_session`] still applies.
    #[must_use]
    pub fn with_spec(mut self, spec: AgentSpec) -> Self {
        self.override_spec = Some(spec);
        self
    }

    /// Adds tools the model may call, in the given order.
    #[must_use]
    pub fn with_tools<I, T>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Tool + 'static,
    {
        self.spec = self.spec.with_tools(tools);
        self
    }

    /// Adds tools that are already shared.
    ///
    /// This is the entry point for a heterogeneous tool list.
    #[must_use]
    pub fn with_shared_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Arc<dyn Tool>>,
    {
        self.spec = self.spec.with_shared_tools(tools);
        self
    }

    /// Uses `session` as the agent's event log and read model.
    ///
    /// This is the only way to start from durability: pass a session built by
    /// [`TurnSession::resume`]. It takes precedence over
    /// [`AgentBuilder::with_event_store`].
    #[must_use]
    pub fn with_session(mut self, session: TurnSession) -> Self {
        self.session = Some(session);
        self
    }

    /// Uses `reader` and `writer` as the agent's event store.
    ///
    /// The log must be empty; a non-empty log belongs in
    /// [`AgentBuilder::with_session`] with a resumed session, because
    /// [`AgentBuilder::build`] cannot await the restore.
    #[must_use]
    pub fn with_event_store(
        mut self,
        reader: EventReaderHandle,
        writer: EventWriterHandle,
    ) -> Self {
        self.event_store = Some((reader, writer));
        self
    }

    /// Sets the context policy for the session built by `build`.
    #[must_use]
    pub fn with_history_policy(mut self, policy: HistoryPolicyHandle) -> Self {
        self.history_policy = Some(policy.clone());
        self.spec = self.spec.with_history_policy(policy);
        self
    }

    /// Injects the summarizer context policies may use.
    ///
    /// The policy receives it through `PolicyCapabilities`; the provider is
    /// still used only by the engine.
    #[must_use]
    pub fn with_summarizer(mut self, summarizer: SummarizerHandle) -> Self {
        self.summarizer = Some(summarizer.clone());
        self.spec = self.spec.with_summarizer(summarizer);
        self
    }

    /// Sets the per-response output token budget.
    #[must_use]
    pub fn max_output(mut self, max_output: u32) -> Self {
        self.spec = self.spec.max_output(max_output);
        self
    }

    /// Sets the round-trip cap for one turn.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.spec = self.spec.with_max_iterations(max_iterations);
        self
    }

    /// Sets the explicit input-token budget for one request context.
    #[must_use]
    pub fn with_context_budget(mut self, budget: u64) -> Self {
        self.spec = self.spec.with_context_budget(budget);
        self
    }

    /// Sets the provider's total context window in tokens.
    #[must_use]
    pub fn with_context_window(mut self, window: u64) -> Self {
        self.spec = self.spec.with_context_window(window);
        self
    }

    /// Sets the system prompt sent with every request.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.spec = self.spec.with_system_prompt(prompt);
        self
    }

    /// Provides skills the model can load on demand.
    ///
    /// When the set is non-empty, the system prompt gains a catalog and a
    /// `Skill` tool is registered. Skills are frozen when the agent is built.
    #[must_use]
    pub fn with_skills(mut self, skills: SkillSet) -> Self {
        self.spec = self.spec.with_skills(skills);
        self
    }

    /// Reports turn progress to `observer`.
    ///
    /// The observer receives streamed text, tool lifecycle, usage, and final
    /// answer events for every turn this agent runs.
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.spec = self.spec.with_observer(observer);
        self
    }

    /// Sets the approval policy for every tool call.
    ///
    /// Without a policy the registry uses [`DenyWrites`], which allows
    /// read-only tools and denies the rest. A policy is baked into the registry
    /// when the spec is built; if [`AgentBuilder::with_spec`] supplies a
    /// prebuilt spec, this setting is ignored. Build a new spec to change the
    /// policy of an existing one.
    #[must_use]
    pub fn with_approval_policy(mut self, policy: Arc<dyn ApprovalPolicy>) -> Self {
        self.spec = self.spec.with_approval_policy(policy);
        self
    }

    /// Validates the configuration and builds the agent.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the output budget is zero, a tool name is
    /// invalid or duplicated, or the composed system prompt is too long.
    pub fn build(self) -> Result<Agent<P>, BuildError> {
        let mut spec = match self.override_spec {
            Some(spec) => spec,
            None => self.spec.build()?,
        };
        let policy = self
            .history_policy
            .unwrap_or_else(|| spec.history_policy().clone());
        // Keep the spec and the session on the same policy, including when a
        // prebuilt spec is supplied through `with_spec`.
        spec = spec.with_history_policy(policy.clone());
        let session = match self.session {
            Some(session) => session,
            None => match self.event_store {
                Some((reader, writer)) => TurnSession::new(reader, writer, policy),
                None => TurnSession::in_memory_with_policy(policy),
            },
        };
        let session = match self.summarizer {
            Some(summarizer) => session.with_summarizer(summarizer),
            None => session,
        };
        Ok(Agent {
            provider: self.provider,
            spec,
            session,
        })
    }
}

fn composed_system_prompt(
    base: Option<&Prompt>,
    skills: &SkillSet,
) -> Result<Option<Prompt>, BuildError> {
    let Some(catalog) = skill_tool::catalog(skills) else {
        return Ok(base.cloned());
    };
    let prompt = match base {
        Some(base) => {
            let mut text = String::with_capacity(base.as_str().len() + 2 + catalog.as_str().len());
            text.push_str(base.as_str());
            text.push_str("\n\n");
            text.push_str(catalog.as_str());
            Prompt::try_from(text)?
        }
        None => Prompt::try_from(catalog.as_str())?,
    };
    Ok(Some(prompt))
}

/// A configured agent that remembers its conversation across turns.
pub struct Agent<P> {
    provider: P,
    spec: AgentSpec,
    session: TurnSession,
}

impl<P> fmt::Debug for Agent<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Agent")
            .field("spec", &self.spec)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl<P: Provider> Agent<P> {
    /// Runs one user turn, including any tool calls the model requests.
    ///
    /// Every message produced during the turn is appended to the agent's
    /// history.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError`] when the provider fails or the model never stops
    /// calling tools.
    pub async fn run_turn(&mut self, prompt: Prompt) -> Result<TurnResult, TurnError> {
        self.run_turn_with_context(&RequestContext::default(), prompt)
            .await
    }

    /// Runs one user turn under a caller-supplied request context.
    ///
    /// The context's trace identifier, deadline, cancellation signal, and
    /// extensions reach every tool, the approval policy, the observer, and any
    /// context-policy work.
    ///
    /// # Errors
    ///
    /// Same as [`Agent::run_turn`], plus [`TurnError::DeadlineExceeded`] and
    /// [`TurnError::Cancelled`] when the context aborts the turn.
    pub async fn run_turn_with_context(
        &mut self,
        context: &RequestContext,
        prompt: Prompt,
    ) -> Result<TurnResult, TurnError> {
        self.spec
            .run_with_session(&self.provider, &mut self.session, context, prompt)
            .await
    }

    /// Runs one turn and parses the final answer into `T`.
    ///
    /// The JSON Schema is generated from `T` and sent with every request. If
    /// the final text does not decode into `T`, one repair turn is attempted
    /// before the error is returned.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Turn`] when the provider fails,
    /// [`AgentError::Output`] when the model refuses, is truncated, or still
    /// does not match the schema after one repair turn, and
    /// [`AgentError::Schema`] when the schema cannot be serialized.
    pub async fn run_turn_as<T>(&mut self, prompt: Prompt) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        self.run_turn_as_with_context(&RequestContext::default(), prompt)
            .await
    }

    /// Runs one structured turn under a caller-supplied request context.
    ///
    /// # Errors
    ///
    /// Same as [`Agent::run_turn_as`].
    pub async fn run_turn_as_with_context<T>(
        &mut self,
        context: &RequestContext,
        prompt: Prompt,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        self.spec
            .run_as_with_session(&self.provider, &mut self.session, context, prompt)
            .await
    }

    /// Runs one turn with a caller-supplied schema and parses the final answer
    /// into `T`.
    ///
    /// The schema is sanitized for Anthropic structured outputs before use.
    ///
    /// # Errors
    ///
    /// Same as [`Agent::run_turn_as`], without the repair turn.
    pub async fn run_turn_with_schema<T>(
        &mut self,
        prompt: Prompt,
        schema: Value,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned,
    {
        self.run_turn_with_schema_and_context(&RequestContext::default(), prompt, schema)
            .await
    }

    /// Runs one turn with a caller-supplied schema and request context.
    ///
    /// # Errors
    ///
    /// Same as [`Agent::run_turn_with_schema`].
    pub async fn run_turn_with_schema_and_context<T>(
        &mut self,
        context: &RequestContext,
        prompt: Prompt,
        schema: Value,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned,
    {
        self.spec
            .run_with_schema_into_session(
                &self.provider,
                &mut self.session,
                context,
                prompt,
                schema,
            )
            .await
    }

    /// The accumulated conversation.
    #[must_use]
    pub fn history(&self) -> &History {
        self.session.history()
    }

    /// The session backing this agent's event log and read model.
    #[must_use]
    pub fn session(&self) -> &TurnSession {
        &self.session
    }

    /// The registered tools.
    #[must_use]
    pub fn tools(&self) -> &ToolRegistry {
        self.spec.tools()
    }

    /// The skills registered with this agent.
    #[must_use]
    pub fn skills(&self) -> &SkillSet {
        self.spec.skills()
    }

    /// The provider-independent configuration.
    #[must_use]
    pub fn spec(&self) -> &AgentSpec {
        &self.spec
    }

    /// The active provider backend.
    #[must_use]
    pub fn provider(&self) -> &P {
        &self.provider
    }
}

/// A structured turn's parsed value together with its transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct StructuredTurn<T> {
    /// The value parsed from the final model response.
    pub value: T,
    /// The full turn, including tool calls and token usage.
    pub result: TurnResult,
}

fn repair_prompt(problem: &str) -> Result<Prompt, AgentError> {
    let message = format!(
        "上一次输出无法解析为要求的 JSON（{problem}）。请只输出符合 JSON Schema 的单个 JSON 值，不要包含解释或 Markdown 代码块。"
    );
    Prompt::try_from(message).map_err(AgentError::from)
}

/// Failures returned by [`AgentBuilder::build`].
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum BuildError {
    /// The output token budget must be positive.
    #[error("max_output must be greater than zero")]
    InvalidMaxOutput,
    /// A tool name was invalid or duplicated.
    #[error(transparent)]
    Tools(#[from] RegistryError),
    /// The composed system prompt exceeded [`Prompt::MAX_LEN`].
    #[error(transparent)]
    SystemPrompt(#[from] PromptError),
}

/// Failures returned by the structured turn methods.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AgentError {
    /// The turn itself failed.
    #[error(transparent)]
    Turn(#[from] TurnError),
    /// The final text did not satisfy the requested output shape.
    #[error(transparent)]
    Output(#[from] StructuredOutputError),
    /// The repair prompt could not be constructed.
    #[error(transparent)]
    Prompt(#[from] PromptError),
    /// The JSON Schema could not be serialized.
    #[error("could not serialize the JSON schema: {message}")]
    Schema {
        /// The serialization failure.
        message: Text,
    },
}

pub use agnes_history::History;
pub use agnes_message::{ContentBlock, Message, Prompt, PromptError, Role, Text, ToolId, ToolName};
pub use agnes_provider::{
    CompletionRequest, CompletionResponse, MockProvider, ModelId, Provider, ProviderError,
    ProviderKind, StopReason, Usage,
};
pub use agnes_runtime::{Cancellation, RequestContext};
pub use agnes_skill::SkillSet;
pub use agnes_tool::{
    AllowAll, Approval, ApprovalPolicy, ApprovalRequest, AuthorizeError, AuthorizedCall, Bash,
    DenyAll, DenyWrites, Edit, Glob, Grep, Read, RegistryError, Tool, ToolAccess, ToolError,
    ToolPreview, ToolRegistry, Workspace, Write,
};
pub use agnes_turn::{
    AgentEvent, BudgetLimit, DEFAULT_MAX_ITERATIONS, HistoryPolicyHandle, ProviderSummarizer,
    RawHistoryPolicy, StructuredOutputError, SummarizerHandle, SummaryHistoryPolicy, ToolCall,
    ToolCallRecord, TurnBudget, TurnEngine, TurnError, TurnObserver, TurnResult, TurnSession,
};
pub use spec::{AgentRun, AgentSpec, AgentSpecBuilder, StructuredAgentRun};

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use agnes_history::{
        Event, EventReaderHandle, EventWriter, EventWriterHandle, InMemoryEventLog, Seq,
    };
    use agnes_message::{ContentBlock, Prompt, PromptError, Text, ToolId, ToolName};
    use agnes_provider::{
        CompletionRequest, CompletionResponse, ModelId, Provider, ProviderError, ProviderKind,
        StopReason, Usage,
    };
    use agnes_skill::{Skill, SkillSet};
    use async_trait::async_trait;
    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::{
        AgentBuilder, AgentError, AgentEvent, AgentSpec, BuildError, HistoryPolicyHandle,
        MockProvider, RawHistoryPolicy, RequestContext, StructuredAgentRun, StructuredOutputError,
        StructuredTurn, TurnObserver, TurnSession,
    };
    use agnes_turn::{
        ContextError, HistoryPolicy, MaterializeRequest, PolicyCapabilities, Projection,
        RestoreRequest,
    };

    #[derive(Clone, Default)]
    struct RecordingObserver {
        events: Arc<Mutex<Vec<AgentEvent>>>,
    }

    impl TurnObserver for RecordingObserver {
        fn on_event(&self, _context: &RequestContext, event: &AgentEvent) {
            self.events
                .lock()
                .expect("the observer is not poisoned")
                .push(event.clone());
        }
    }

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct Weather {
        city: String,
        temperature_c: f64,
    }

    #[derive(Clone, Default)]
    struct Recording {
        systems: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl Recording {
        fn provider(&self) -> RecordingProvider {
            RecordingProvider {
                systems: Arc::clone(&self.systems),
                model: ModelId::try_from("mock").unwrap(),
            }
        }

        fn systems(&self) -> Vec<Option<String>> {
            self.systems
                .lock()
                .expect("recording is not poisoned")
                .clone()
        }
    }

    struct RecordingProvider {
        systems: Arc<Mutex<Vec<Option<String>>>>,
        model: ModelId,
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        async fn complete(
            &self,
            request: CompletionRequest<'_>,
        ) -> Result<CompletionResponse, ProviderError> {
            self.systems
                .lock()
                .expect("recording is not poisoned")
                .push(request.system.first().map(|block| block.text.to_owned()));
            Ok(CompletionResponse {
                content: vec![ContentBlock::Text {
                    text: Text::from("ok"),
                }],
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            })
        }

        fn model(&self) -> &ModelId {
            &self.model
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    fn demo_skill() -> Skill {
        Skill::from_markdown("---\nname: demo\ndescription: Does things.\n---\nBody.").unwrap()
    }

    fn demo_skills() -> SkillSet {
        SkillSet::new([demo_skill()]).unwrap()
    }

    fn text_response(value: &str, stop_reason: StopReason) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
            stop_reason,
            usage: Usage::default(),
        }
    }

    fn text_response_with_usage(
        value: &str,
        stop_reason: StopReason,
        usage: Usage,
    ) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
            stop_reason,
            usage,
        }
    }

    fn structured_agent(provider: MockProvider) -> super::Agent<MockProvider> {
        AgentBuilder::new(provider)
            .max_output(200)
            .build()
            .expect("the test agent builds")
    }

    #[test]
    fn rejects_a_zero_output_budget() {
        assert!(matches!(
            AgentBuilder::new(MockProvider::new()).max_output(0).build(),
            Err(BuildError::InvalidMaxOutput)
        ));
    }

    #[tokio::test]
    async fn forwards_turn_events_to_the_observer() {
        let observer = RecordingObserver::default();
        let mut agent = AgentBuilder::new(MockProvider::new())
            .max_output(100)
            .with_observer(Arc::new(observer.clone()))
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("你好").unwrap())
            .await
            .unwrap();

        let events = observer
            .events
            .lock()
            .expect("the observer is not poisoned")
            .clone();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Usage { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Result { .. }))
        );
    }

    #[tokio::test]
    async fn mock_agent_echoes_and_remembers_the_conversation() {
        let mut agent = AgentBuilder::new(MockProvider::new())
            .max_output(100)
            .with_system_prompt(Prompt::try_from("be helpful").unwrap())
            .build()
            .unwrap();

        let result = agent
            .run_turn(Prompt::try_from("你好").unwrap())
            .await
            .unwrap();

        assert_eq!(result.final_text.as_str(), "你好");
        assert_eq!(result.tool_calls.len(), 0);
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn an_agent_keeps_one_session_across_turns() {
        let mut agent = AgentBuilder::new(MockProvider::new())
            .max_output(100)
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("first").unwrap())
            .await
            .unwrap();
        agent
            .run_turn(Prompt::try_from("second").unwrap())
            .await
            .unwrap();

        assert_eq!(agent.history().len(), 4);
        assert_eq!(
            agent.session().reader().latest_seq().await.unwrap(),
            Seq::from(10)
        );
        assert_eq!(
            agent.session().history().materialized_through(),
            Some(Seq::from(10))
        );
    }

    #[tokio::test]
    async fn a_builder_can_start_from_an_empty_event_store() {
        let log = InMemoryEventLog::new();
        let reader = EventReaderHandle::new(log.clone());
        let mut agent = AgentBuilder::new(MockProvider::new())
            .max_output(100)
            .with_event_store(reader.clone(), EventWriterHandle::new(log))
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("persisted").unwrap())
            .await
            .unwrap();

        assert_eq!(reader.latest_seq().await.unwrap(), Seq::from(5));
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn a_builder_session_resumes_a_finished_log() {
        let log = InMemoryEventLog::new();
        log.append(Event::TurnStarted).await.unwrap();
        log.append(Event::UserMessage(super::Message {
            role: super::Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from("earlier"),
            }],
        }))
        .await
        .unwrap();
        log.append(Event::TurnFinished {
            turn_start: Seq::START,
        })
        .await
        .unwrap();
        let session = TurnSession::resume(
            EventReaderHandle::new(log.clone()),
            EventWriterHandle::new(log),
            HistoryPolicyHandle::new(RawHistoryPolicy),
        )
        .await
        .unwrap();
        let mut agent = AgentBuilder::new(MockProvider::new())
            .max_output(100)
            .with_session(session)
            .build()
            .unwrap();

        assert_eq!(agent.history().len(), 1);
        agent
            .run_turn(Prompt::try_from("second").unwrap())
            .await
            .unwrap();

        assert_eq!(agent.history().len(), 3);
        assert_eq!(
            agent.session().reader().latest_seq().await.unwrap(),
            Seq::from(8)
        );
    }

    struct FailingPolicy;

    impl HistoryPolicy for FailingPolicy {
        fn restore(
            &self,
            _reader: &EventReaderHandle,
            _request: RestoreRequest<'_>,
        ) -> impl std::future::Future<Output = Result<Projection, ContextError>> + Send {
            std::future::ready(Err(ContextError::Policy {
                message: Text::from("no context"),
            }))
        }

        fn materialize(
            &self,
            _history: &super::History,
            _reader: &EventReaderHandle,
            _request: MaterializeRequest<'_>,
            _capabilities: PolicyCapabilities<'_>,
        ) -> impl std::future::Future<Output = Result<Projection, ContextError>> + Send {
            std::future::ready(Err(ContextError::Policy {
                message: Text::from("no context"),
            }))
        }
    }

    #[tokio::test]
    async fn builder_policy_applies_to_a_prebuilt_spec() {
        let provider = MockProvider::new();
        let spec = AgentSpec::builder()
            .max_output(100)
            .build()
            .expect("the spec builds");
        let mut agent = AgentBuilder::new(provider)
            .with_spec(spec)
            .with_history_policy(HistoryPolicyHandle::new(FailingPolicy))
            .build()
            .unwrap();

        let error = agent
            .run_turn(Prompt::try_from("hello").unwrap())
            .await
            .expect_err("the policy fails before the provider runs");
        assert!(matches!(error, super::TurnError::Context { .. }));

        let spec_error = agent
            .spec()
            .run_once(agent.provider(), Prompt::try_from("again").unwrap())
            .await
            .expect_err("the prebuilt spec now carries the builder's policy");
        assert!(matches!(spec_error, super::TurnError::Context { .. }));
    }

    #[tokio::test]
    async fn accepts_a_boxed_provider() {
        let provider: Box<dyn Provider> = Box::new(MockProvider::new());
        let mut agent = AgentBuilder::new(provider).build().unwrap();

        let result = agent
            .run_turn(Prompt::try_from("你好").unwrap())
            .await
            .unwrap();

        assert_eq!(result.final_text.as_str(), "你好");
    }

    #[tokio::test]
    async fn parses_structured_output() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"北京","temperature_c":21.5}"#,
            StopReason::EndTurn,
        )]);
        let mut agent = structured_agent(provider);

        let out: StructuredTurn<Weather> = agent
            .run_turn_as(Prompt::try_from("北京天气").unwrap())
            .await
            .unwrap();

        assert_eq!(
            out.value,
            Weather {
                city: "北京".to_owned(),
                temperature_c: 21.5,
            }
        );
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn repairs_one_invalid_response() {
        let provider = MockProvider::with_responses([
            text_response("not json", StopReason::EndTurn),
            text_response(
                r#"{"city":"上海","temperature_c":18.0}"#,
                StopReason::EndTurn,
            ),
        ]);
        let mut agent = structured_agent(provider);

        let out: StructuredTurn<Weather> = agent
            .run_turn_as(Prompt::try_from("上海天气").unwrap())
            .await
            .unwrap();

        assert_eq!(out.value.city, "上海");
        assert_eq!(agent.history().len(), 4);
        assert_eq!(
            agent.session().reader().latest_seq().await.unwrap(),
            Seq::from(10)
        );
    }

    #[tokio::test]
    async fn a_repair_turn_reports_both_turns_usage() {
        let provider = MockProvider::with_responses([
            text_response_with_usage(
                "not json",
                StopReason::EndTurn,
                Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                },
            ),
            text_response_with_usage(
                r#"{"city":"上海","temperature_c":18.0}"#,
                StopReason::EndTurn,
                Usage {
                    input_tokens: 20,
                    output_tokens: 5,
                },
            ),
        ]);
        let mut agent = structured_agent(provider);

        let out: StructuredTurn<Weather> = agent
            .run_turn_as(Prompt::try_from("上海天气").unwrap())
            .await
            .unwrap();

        assert_eq!(
            out.result.usage,
            Usage {
                input_tokens: 30,
                output_tokens: 7,
            }
        );
    }

    #[derive(Clone)]
    struct FailOnRepairProvider {
        calls: Arc<AtomicUsize>,
        model: ModelId,
    }

    #[async_trait]
    impl Provider for FailOnRepairProvider {
        async fn complete(
            &self,
            _request: CompletionRequest<'_>,
        ) -> Result<CompletionResponse, ProviderError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(text_response_with_usage(
                    "not json",
                    StopReason::EndTurn,
                    Usage {
                        input_tokens: 10,
                        output_tokens: 2,
                    },
                ));
            }
            Err(ProviderError::Transport {
                message: Text::from("down"),
            })
        }

        fn model(&self) -> &ModelId {
            &self.model
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    #[tokio::test]
    async fn a_failed_repair_keeps_the_first_turns_usage() {
        let provider = FailOnRepairProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            model: ModelId::try_from("mock").unwrap(),
        };
        let mut agent = AgentBuilder::new(provider).max_output(200).build().unwrap();

        let error = agent
            .run_turn_as::<Weather>(Prompt::try_from("上海天气").unwrap())
            .await
            .expect_err("the repair turn fails");

        match error {
            AgentError::Turn(turn) => assert_eq!(
                turn.usage(),
                Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                }
            ),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn reports_refusals_without_retrying() {
        let provider = MockProvider::with_responses([text_response("", StopReason::Refusal)]);
        let mut agent = structured_agent(provider);

        let error = agent
            .run_turn_as::<Weather>(Prompt::try_from("北京天气").unwrap())
            .await
            .expect_err("a refusal is not parseable");
        assert!(matches!(
            error,
            AgentError::Output(StructuredOutputError::Refused)
        ));
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn reports_truncation() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"北京""#,
            StopReason::MaxTokens,
        )]);
        let mut agent = structured_agent(provider);

        let error = agent
            .run_turn_as::<Weather>(Prompt::try_from("北京天气").unwrap())
            .await
            .expect_err("truncated output cannot be used");
        assert!(matches!(
            error,
            AgentError::Output(StructuredOutputError::Truncated)
        ));
    }

    #[tokio::test]
    async fn accepts_a_caller_supplied_schema() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"广州","temperature_c":30.0}"#,
            StopReason::EndTurn,
        )]);
        let mut agent = structured_agent(provider);
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "city": {"type": "string", "minLength": 1},
                "temperature_c": {"type": "number"}
            },
            "required": ["city", "temperature_c"]
        });

        let out: StructuredTurn<Weather> = agent
            .run_turn_with_schema(Prompt::try_from("广州天气").unwrap(), schema)
            .await
            .unwrap();

        assert_eq!(out.value.city, "广州");
    }

    #[tokio::test]
    async fn appends_the_skill_catalog_to_the_system_prompt() {
        let recording = Recording::default();
        let mut agent = AgentBuilder::new(recording.provider())
            .with_system_prompt(Prompt::try_from("base prompt").unwrap())
            .with_skills(demo_skills())
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("hi").unwrap())
            .await
            .unwrap();

        let systems = recording.systems();
        assert_eq!(systems.len(), 1);
        assert_eq!(
            systems[0].as_deref(),
            Some(
                "base prompt\n\n# Skills\n\nWhen a task matches one of these skills, call the `Skill` tool with its name to load the full instructions.\n\n- demo: Does things."
            )
        );
        assert!(
            agent
                .tools()
                .specs()
                .iter()
                .any(|spec| spec.name.as_str() == "Skill")
        );
        assert_eq!(agent.skills().len(), 1);
    }

    #[tokio::test]
    async fn leaves_the_prompt_and_tools_alone_without_skills() {
        let recording = Recording::default();
        let mut agent = AgentBuilder::new(recording.provider())
            .with_system_prompt(Prompt::try_from("base prompt").unwrap())
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("hi").unwrap())
            .await
            .unwrap();

        let systems = recording.systems();
        assert_eq!(systems[0].as_deref(), Some("base prompt"));
        assert!(
            !agent
                .tools()
                .specs()
                .iter()
                .any(|spec| spec.name.as_str() == "Skill")
        );
        assert!(agent.skills().is_empty());
    }

    #[tokio::test]
    async fn uses_the_catalog_as_the_whole_prompt_without_a_user_prompt() {
        let recording = Recording::default();
        let mut agent = AgentBuilder::new(recording.provider())
            .with_skills(demo_skills())
            .build()
            .unwrap();

        agent
            .run_turn(Prompt::try_from("hi").unwrap())
            .await
            .unwrap();

        let systems = recording.systems();
        let system = systems[0].as_deref().unwrap();
        assert!(system.starts_with("# Skills\n\n"));
        assert!(system.ends_with("- demo: Does things."));
    }

    #[test]
    fn rejects_a_composed_prompt_that_is_too_long() {
        let prompt = Prompt::try_from("x".repeat(Prompt::MAX_LEN)).unwrap();
        let Err(error) = AgentBuilder::new(MockProvider::new())
            .with_system_prompt(prompt)
            .with_skills(demo_skills())
            .build()
        else {
            panic!("the composed system prompt should exceed the limit");
        };
        assert!(matches!(
            error,
            BuildError::SystemPrompt(PromptError::TooLong { .. })
        ));
    }

    #[tokio::test]
    async fn loads_a_skill_through_the_tool_loop() {
        let provider = MockProvider::with_responses([
            CompletionResponse {
                content: vec![ContentBlock::ToolUse {
                    id: ToolId::try_from("call_1").unwrap(),
                    name: ToolName::try_from("Skill").unwrap(),
                    input: serde_json::json!({"name": "demo"}),
                }],
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
            text_response("done", StopReason::EndTurn),
        ]);
        let mut agent = AgentBuilder::new(provider)
            .with_skills(demo_skills())
            .build()
            .unwrap();

        let result = agent
            .run_turn(Prompt::try_from("use demo").unwrap())
            .await
            .unwrap();

        assert_eq!(result.final_text.as_str(), "done");
        assert_eq!(result.tool_calls.len(), 1);
        assert!(!result.tool_calls[0].is_error);
        let output = result.tool_calls[0].output.as_str();
        assert!(output.contains("Skill loaded: demo"));
        assert!(output.contains("This skill has no supporting directory."));
        assert!(output.contains("Body."));
    }

    #[tokio::test]
    async fn run_once_uses_a_fresh_history_for_each_call() {
        let provider = MockProvider::new();
        let spec = AgentSpec::builder()
            .max_output(100)
            .build()
            .expect("the spec builds");

        let first = spec
            .run_once(&provider, Prompt::try_from("first").unwrap())
            .await
            .unwrap();
        let second = spec
            .run_once(&provider, Prompt::try_from("second").unwrap())
            .await
            .unwrap();

        assert_eq!(first.result.final_text.as_str(), "first");
        assert_eq!(first.history.len(), 2);
        assert_eq!(second.result.final_text.as_str(), "second");
        assert_eq!(second.history.len(), 2);
        assert_eq!(first.history.messages()[0].content.len(), 1);
        assert_eq!(first.history.messages()[1].content.len(), 1);
    }

    #[tokio::test]
    async fn run_once_accepts_an_arc_provider() {
        let provider: std::sync::Arc<dyn Provider> = std::sync::Arc::new(MockProvider::new());
        let spec = AgentSpec::builder().max_output(100).build().unwrap();

        let run = spec
            .run_once(&provider, Prompt::try_from("shared").unwrap())
            .await
            .unwrap();

        assert_eq!(run.result.final_text.as_str(), "shared");
        assert_eq!(run.history.len(), 2);
    }

    #[tokio::test]
    async fn run_once_as_returns_the_value_and_the_isolated_history() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"北京","temperature_c":21.5}"#,
            StopReason::EndTurn,
        )]);
        let spec = AgentSpec::builder().max_output(200).build().unwrap();

        let run: StructuredAgentRun<Weather> = spec
            .run_once_as(&provider, Prompt::try_from("北京天气").unwrap())
            .await
            .unwrap();

        assert_eq!(run.value.city, "北京");
        assert_eq!(run.result.usage, Usage::default());
        assert_eq!(run.history.len(), 2);
    }
}
