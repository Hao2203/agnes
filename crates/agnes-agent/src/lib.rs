//! Embeddable agent assembly: a typed configuration, a turn-level service
//! seam with layers, and a stateless type-erased [`Agent`].
//!
//! The host owns the [`TurnSession`] and passes it to
//! each turn through a [`TurnCall`]. The agent is cheap to clone and safe to
//! share; concurrent turns must use distinct sessions.

mod config;
mod factory;
pub mod raw;
mod schema;
mod service;
mod skill_tool;

use std::fmt;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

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
    AgentEvent, BudgetLimit, DEFAULT_MAX_ITERATIONS, DEFAULT_MAX_OUTPUT, HistoryPolicyHandle,
    Layer, ProviderSummarizer, RawHistoryPolicy, SettingsError, StructuredOutputError,
    SummarizerHandle, SummaryHistoryPolicy, ToolCall, ToolCallRecord, TurnBudget, TurnCall,
    TurnEngine, TurnError, TurnResult, TurnService, TurnSession, TurnSettings, TurnSettingsBuilder,
    TurnStream, TurnStreamEvent, drive_turn,
};

pub use config::{AgentConfig, AgentConfigBuilder, BuildError};
pub use factory::{AgentFactory, KernelAgentFactory, SubagentConfig, SystemOverride};
pub use service::KernelService;

use agnes_turn::DynTurnService;

/// A configured, stateless, type-erased agent.
///
/// Cloning is cheap and shares the underlying service chain. Every turn takes
/// its session from the caller; the agent keeps no conversation state.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<dyn DynTurnService>,
}

impl fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Agent { .. }")
    }
}

impl Agent {
    /// Starts building an agent around a provider and a validated
    /// configuration.
    #[must_use]
    pub fn builder(
        provider: Arc<dyn Provider>,
        config: AgentConfig,
    ) -> AgentBuilder<KernelService> {
        AgentBuilder {
            service: KernelService::new(provider, config),
        }
    }

    /// Runs one turn and returns its event stream.
    ///
    /// The stream borrows the session and context from `call`. A successful
    /// turn ends with one [`TurnStreamEvent::Finished`]; a fatal failure ends
    /// with one `Err(TurnError)` item.
    ///
    /// # Errors
    ///
    /// Only failures before the turn starts (from a layer's setup) are
    /// returned here. Turn failures arrive as the stream's terminal error.
    ///
    /// A session is borrowed exclusively for the lifetime of its stream, so
    /// two active turns cannot share one session:
    ///
    /// ```compile_fail
    /// use std::sync::Arc;
    /// use agnes_agent::{
    ///     Agent, AgentConfig, MockProvider, Prompt, RequestContext, TurnCall, TurnSession,
    /// };
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = AgentConfig::builder().max_output(100).build()?;
    /// let agent = Agent::builder(Arc::new(MockProvider::new()), config).build();
    /// let context = RequestContext::new();
    /// let mut session = TurnSession::in_memory();
    /// let first = agent
    ///     .run_turn(TurnCall {
    ///         session: &mut session,
    ///         context: &context,
    ///         prompt: Prompt::try_from("one")?,
    ///         output_schema: None,
    ///     })
    ///     .await?;
    /// let second = agent
    ///     .run_turn(TurnCall {
    ///         session: &mut session,
    ///         context: &context,
    ///         prompt: Prompt::try_from("two")?,
    ///         output_schema: None,
    ///     })
    ///     .await?;
    /// let _ = (first, second);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn run_turn<'a>(&'a self, call: TurnCall<'a>) -> Result<TurnStream<'a>, TurnError> {
        self.inner.run_turn(call).await
    }

    /// Runs one turn and consumes its stream to the terminal result.
    ///
    /// # Errors
    ///
    /// Returns the turn's failure when the stream ends with an error, or
    /// [`TurnError::Incomplete`] when a layer ends the stream without a result.
    pub async fn run_turn_to_completion<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> Result<TurnResult, TurnError> {
        self.run_turn_to_completion_observed(call, |_| {}).await
    }

    /// Runs one turn, forwards every progress event to `on_event`, and
    /// consumes the stream to the terminal result.
    ///
    /// # Errors
    ///
    /// Returns the turn's failure when the stream ends with an error, or
    /// [`TurnError::Incomplete`] when a layer ends the stream without a result.
    pub async fn run_turn_to_completion_observed<'a>(
        &'a self,
        call: TurnCall<'a>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnResult, TurnError> {
        let mut stream = self.run_turn(call).await?;
        drive_turn(&mut stream, &mut on_event).await
    }

    /// Runs one turn constrained to `T`'s JSON Schema and parses the answer.
    ///
    /// If the final text is not valid JSON, one repair turn is attempted in
    /// the same session before the error is returned. See
    /// [`Agent::run_turn_as_observed`] for the cumulative usage and observed
    /// events.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Turn`] when the provider fails,
    /// [`AgentError::Output`] when the model refuses, is truncated, or still
    /// does not match the schema after one repair turn,
    /// [`AgentError::Schema`] when the schema cannot be serialized, and
    /// [`AgentError::Prompt`] when a repair prompt cannot be constructed.
    pub async fn run_turn_as<T>(&self, call: TurnCall<'_>) -> Result<T, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        Ok(self.run_turn_as_observed(call, |_| {}).await?.value)
    }

    /// Runs one turn constrained to `T`'s JSON Schema, forwards every progress
    /// event to `on_event`, and returns the parsed value with the usage of both
    /// the initial turn and any repair turn.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Turn`] when the provider fails,
    /// [`AgentError::Output`] when the model refuses, is truncated, or still
    /// does not match the schema after one repair turn (with cumulative usage),
    /// [`AgentError::Schema`] when the schema cannot be serialized, and
    /// [`AgentError::Prompt`] when a repair prompt cannot be constructed.
    pub async fn run_turn_as_observed<T>(
        &self,
        call: TurnCall<'_>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let TurnCall {
            session,
            context,
            prompt,
            ..
        } = call;
        let schema = schema_for::<T>()?;
        let first = self
            .run_turn_to_completion_observed(
                TurnCall {
                    session: &mut *session,
                    context,
                    prompt: prompt.clone(),
                    output_schema: Some(&schema),
                },
                &mut on_event,
            )
            .await?;
        let first_usage = first.usage;
        match first.parse::<T>() {
            Ok(value) => Ok(StructuredTurn {
                value,
                usage: first_usage,
            }),
            Err(StructuredOutputError::InvalidJson { source }) => {
                let problem = source.to_string();
                let repair =
                    build_repair_prompt(&problem).map_err(|source| AgentError::Prompt {
                        source,
                        usage: first_usage,
                    })?;
                let mut result = self
                    .run_turn_to_completion_observed(
                        TurnCall {
                            session: &mut *session,
                            context,
                            prompt: repair,
                            output_schema: Some(&schema),
                        },
                        &mut on_event,
                    )
                    .await
                    .map_err(|error| AgentError::Turn(error.with_added_usage(first_usage)))?;
                // A repair turn runs in the same session; report both turns'
                // token usage so callers do not lose the first attempt.
                result.usage += first_usage;
                let usage = result.usage;
                let value = result
                    .parse::<T>()
                    .map_err(|source| AgentError::Output { source, usage })?;
                Ok(StructuredTurn { value, usage })
            }
            Err(source) => Err(AgentError::Output {
                source,
                usage: first_usage,
            }),
        }
    }
}

/// A parsed structured result together with the usage spent producing it.
#[derive(Debug, Clone, PartialEq)]
pub struct StructuredTurn<T> {
    /// The parsed final answer.
    pub value: T,
    /// Token usage across the turn and any repair turn.
    pub usage: Usage,
}

/// Builds an [`Agent`], accumulating layers as a nested type.
///
/// Layers are applied outside-in: the first layer wraps the base service and
/// each later layer wraps the previous result. [`AgentBuilder::build`] erases
/// the chain once.
pub struct AgentBuilder<S = KernelService> {
    service: S,
}

impl<S> fmt::Debug for AgentBuilder<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AgentBuilder { .. }")
    }
}

impl<S> AgentBuilder<S>
where
    S: TurnService + 'static,
{
    /// Wraps the current service with `layer`.
    #[must_use]
    pub fn layer<L>(self, layer: L) -> AgentBuilder<L::Service>
    where
        L: agnes_turn::Layer<S>,
        L::Service: TurnService + 'static,
    {
        let service = layer.layer(self.service);
        drop(layer);
        AgentBuilder { service }
    }

    /// Erases the service chain and returns the shareable agent.
    #[must_use]
    pub fn build(self) -> Agent {
        Agent {
            inner: Arc::new(self.service),
        }
    }
}

/// Generates a sanitized JSON Schema for `T`.
///
/// # Errors
///
/// Returns [`AgentError::Schema`] when the schema cannot be serialized.
pub fn schema_for<T: JsonSchema>() -> Result<Value, AgentError> {
    schema::for_type::<T>().map_err(|source| AgentError::Schema { source })
}

/// Builds the repair prompt for a structured output that failed to parse.
///
/// # Errors
///
/// Returns [`AgentError::Prompt`] when the prompt cannot be constructed.
pub fn repair_prompt(problem: &str) -> Result<Prompt, AgentError> {
    build_repair_prompt(problem).map_err(AgentError::from)
}

fn build_repair_prompt(problem: &str) -> Result<Prompt, PromptError> {
    let message = format!(
        "上一次输出无法解析为要求的 JSON（{problem}）。请只输出符合 JSON Schema 的单个 JSON 值，不要包含解释或 Markdown 代码块。"
    );
    Prompt::try_from(message)
}

/// Failures returned by the structured turn methods.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AgentError {
    /// The turn itself failed.
    #[error(transparent)]
    Turn(#[from] TurnError),
    /// The final text did not satisfy the requested output shape.
    #[error("The agent could not produce the requested structured output.")]
    Output {
        /// The structured-output failure.
        #[source]
        source: StructuredOutputError,
        /// Token usage accumulated across the turn and any repair turn.
        usage: Usage,
    },
    /// The repair prompt could not be constructed.
    #[error("The repair prompt could not be built.")]
    Prompt {
        /// The prompt construction failure.
        #[source]
        source: PromptError,
        /// Token usage accumulated before the prompt failed.
        usage: Usage,
    },
    /// The JSON Schema could not be serialized.
    #[error("The JSON schema could not be serialized.")]
    Schema {
        /// The serialization failure.
        #[source]
        source: serde_json::Error,
    },
}

impl AgentError {
    /// Token usage accumulated before the failure.
    #[must_use]
    pub fn usage(&self) -> Usage {
        match self {
            Self::Turn(error) => error.usage(),
            Self::Output { usage, .. } | Self::Prompt { usage, .. } => *usage,
            Self::Schema { .. } => Usage::default(),
        }
    }

    /// Whether retrying the whole call may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Turn(error) => error.is_retryable(),
            Self::Output { .. } | Self::Prompt { .. } | Self::Schema { .. } => false,
        }
    }
}

impl From<PromptError> for AgentError {
    fn from(source: PromptError) -> Self {
        Self::Prompt {
            source,
            usage: Usage::default(),
        }
    }
}

impl From<StructuredOutputError> for AgentError {
    fn from(source: StructuredOutputError) -> Self {
        Self::Output {
            source,
            usage: Usage::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context as TaskContext, Poll};
    use std::time::Duration;

    use agnes_history::EventWriter;
    use futures_util::{Stream, StreamExt};
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::json;
    use tokio::time::Sleep;

    use super::*;
    use crate::raw::{Layer, TurnCall};

    struct RecordingLayer {
        label: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    struct RecordingService<S> {
        inner: S,
        label: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl<S> Layer<S> for RecordingLayer
    where
        S: TurnService + 'static,
    {
        type Service = RecordingService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            RecordingService {
                inner,
                label: self.label,
                log: Arc::clone(&self.log),
            }
        }
    }

    impl<S> TurnService for RecordingService<S>
    where
        S: TurnService + 'static,
    {
        fn run_turn<'a>(
            &'a self,
            call: TurnCall<'a>,
        ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a {
            self.log
                .lock()
                .expect("the log is not poisoned")
                .push(format!("{} enter", self.label));
            let inner = self.inner.run_turn(call);
            let log = Arc::clone(&self.log);
            let label = self.label;
            async move {
                let stream = inner.await?;
                let mapped = stream.map(move |item| {
                    if matches!(&item, Ok(TurnStreamEvent::Finished(_)) | Err(_)) {
                        log.lock()
                            .expect("the log is not poisoned")
                            .push(format!("{label} done"));
                    }
                    item
                });
                let boxed: TurnStream<'a> = Box::pin(mapped);
                Ok(boxed)
            }
        }
    }

    struct RewriteLayer;

    struct RewriteService<S> {
        inner: S,
    }

    impl<S> Layer<S> for RewriteLayer
    where
        S: TurnService + 'static,
    {
        type Service = RewriteService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            RewriteService { inner }
        }
    }

    impl<S> TurnService for RewriteService<S>
    where
        S: TurnService + 'static,
    {
        fn run_turn<'a>(
            &'a self,
            call: TurnCall<'a>,
        ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a {
            let inner = self.inner.run_turn(call);
            async move {
                let stream = inner.await?;
                let mapped = stream.filter_map(|item| async move {
                    match item {
                        Ok(TurnStreamEvent::Event(AgentEvent::Usage { .. })) => None,
                        Ok(TurnStreamEvent::Finished(mut result)) => {
                            result.final_text =
                                Text::from(format!("{}!", result.final_text.as_str()));
                            Some(Ok(TurnStreamEvent::Finished(result)))
                        }
                        other => Some(other),
                    }
                });
                let boxed: TurnStream<'a> = Box::pin(mapped);
                Ok(boxed)
            }
        }
    }

    fn config() -> AgentConfig {
        AgentConfig::builder()
            .max_output(100)
            .build()
            .expect("the config builds")
    }

    fn mock_agent() -> Agent {
        Agent::builder(Arc::new(MockProvider::new()), config()).build()
    }

    fn call<'a>(
        session: &'a mut TurnSession,
        context: &'a RequestContext,
        prompt: &str,
    ) -> TurnCall<'a> {
        TurnCall {
            session,
            context,
            prompt: Prompt::try_from(prompt).expect("the prompt is valid"),
            output_schema: None,
        }
    }

    #[test]
    fn config_rejects_invalid_builds() {
        assert!(matches!(
            AgentConfig::builder().max_output(0).build(),
            Err(BuildError::InvalidMaxOutput)
        ));
    }

    #[test]
    fn config_keeps_skill_catalog_and_tool() {
        use agnes_skill::Skill;
        let skills = SkillSet::new([Skill::from_markdown(
            "---\nname: demo\ndescription: Does things.\n---\nBody.",
        )
        .unwrap()])
        .unwrap();
        let config = AgentConfig::builder()
            .with_skills(skills)
            .build()
            .expect("the config builds");
        assert!(
            config
                .tools()
                .contains(&ToolName::try_from("Skill").unwrap())
        );
        assert!(
            config
                .system_prompt()
                .is_some_and(|prompt| prompt.as_str().contains("demo"))
        );
    }

    #[tokio::test]
    async fn agent_is_cheap_clone_and_runs_independent_sessions() {
        let agent = mock_agent();
        let copy = agent.clone();
        let context = RequestContext::new();
        let mut first = TurnSession::in_memory();
        let mut second = TurnSession::in_memory();

        let (one, two) = tokio::join!(
            agent.run_turn_to_completion(call(&mut first, &context, "first")),
            copy.run_turn_to_completion(call(&mut second, &context, "second")),
        );
        assert_eq!(one.unwrap().final_text.as_str(), "first");
        assert_eq!(two.unwrap().final_text.as_str(), "second");
        assert_eq!(first.history().len(), 2);
        assert_eq!(second.history().len(), 2);
    }

    #[tokio::test]
    async fn turns_append_to_a_host_resumed_session() {
        let log = agnes_history::InMemoryEventLog::new();
        log.append(agnes_history::Event::TurnStarted).await.unwrap();
        log.append(agnes_history::Event::UserMessage(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from("earlier"),
            }],
        }))
        .await
        .unwrap();
        log.append(agnes_history::Event::TurnFinished {
            turn_start: agnes_history::Seq::START,
        })
        .await
        .unwrap();
        let mut session = TurnSession::resume(
            agnes_history::EventReaderHandle::new(log.clone()),
            agnes_history::EventWriterHandle::new(log),
            HistoryPolicyHandle::new(RawHistoryPolicy),
        )
        .await
        .unwrap();
        assert_eq!(session.history().len(), 1);

        let agent = mock_agent();
        let context = RequestContext::new();
        agent
            .run_turn_to_completion(call(&mut session, &context, "second"))
            .await
            .unwrap();

        assert_eq!(session.history().len(), 3);
        assert_eq!(
            session.history().materialized_through(),
            Some(agnes_history::Seq::from(8))
        );
    }

    #[tokio::test]
    async fn layer_order_is_outside_in_and_erased_at_build() {
        let log = Arc::new(Mutex::new(Vec::new()));
        // Each later layer wraps the previous one, so the last layer added is
        // outermost.
        let agent = Agent::builder(Arc::new(MockProvider::new()), config())
            .layer(RecordingLayer {
                label: "inner",
                log: Arc::clone(&log),
            })
            .layer(RecordingLayer {
                label: "outer",
                log: Arc::clone(&log),
            })
            .build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        agent
            .run_turn_to_completion(call(&mut session, &context, "hi"))
            .await
            .unwrap();
        assert_eq!(
            *log.lock().expect("the log is not poisoned"),
            vec!["outer enter", "inner enter", "inner done", "outer done"]
        );
    }

    #[tokio::test]
    async fn layer_can_rewrite_stream_events_without_buffering() {
        let agent = Agent::builder(Arc::new(MockProvider::new()), config())
            .layer(RewriteLayer)
            .build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let mut stream = agent
            .run_turn(call(&mut session, &context, "hi"))
            .await
            .unwrap();
        let mut events = Vec::new();
        let mut finished = None;
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                TurnStreamEvent::Event(event) => events.push(event),
                TurnStreamEvent::Finished(result) => finished = Some(result),
            }
        }
        assert!(finished.unwrap().final_text.as_str().ends_with('!'));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Usage { .. }))
        );
    }

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct Weather {
        city: String,
        temperature_c: f64,
    }

    #[derive(Debug, JsonSchema)]
    struct HugeDeserializeFailure;

    impl<'de> Deserialize<'de> for HugeDeserializeFailure {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct Visitor;

            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = HugeDeserializeFailure;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("an object")
                }

                fn visit_map<A>(self, _map: A) -> Result<Self::Value, A::Error>
                where
                    A: serde::de::MapAccess<'de>,
                {
                    Err(serde::de::Error::custom("x".repeat(Prompt::MAX_LEN + 1)))
                }
            }

            deserializer.deserialize_map(Visitor)
        }
    }

    fn text_with_usage(text: &str, input_tokens: u32, output_tokens: u32) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens,
                output_tokens,
            },
        }
    }

    #[tokio::test]
    async fn structured_turn_repairs_once_in_the_same_session() {
        let provider = MockProvider::with_responses([
            text_with_usage("not json", 1, 2),
            text_with_usage(r#"{"city":"Paris","temperature_c":21.5}"#, 3, 4),
        ]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let value = agent
            .run_turn_as::<Weather>(call(&mut session, &context, "weather?"))
            .await
            .unwrap();

        assert_eq!(
            value,
            Weather {
                city: "Paris".to_owned(),
                temperature_c: 21.5,
            }
        );
        assert_eq!(session.history().len(), 4);
    }

    #[tokio::test]
    async fn structured_turn_observed_reports_combined_usage_and_events() {
        let provider = MockProvider::with_responses([
            text_with_usage("not json", 1, 2),
            text_with_usage(r#"{"city":"Paris","temperature_c":21.5}"#, 3, 4),
        ]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let mut events = Vec::new();
        let structured = agent
            .run_turn_as_observed::<Weather>(call(&mut session, &context, "weather?"), |event| {
                events.push(event);
            })
            .await
            .unwrap();

        assert_eq!(structured.value.city, "Paris");
        assert_eq!(
            structured.usage,
            Usage {
                input_tokens: 4,
                output_tokens: 6,
            }
        );
        let usage_events = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::Usage { .. }))
            .count();
        assert_eq!(usage_events, 2);
    }

    #[tokio::test]
    async fn structured_output_failure_carries_cumulative_usage() {
        let provider = MockProvider::with_responses([
            text_with_usage("not json", 1, 2),
            text_with_usage("still not json", 3, 4),
        ]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let error = agent
            .run_turn_as::<Weather>(call(&mut session, &context, "weather?"))
            .await
            .unwrap_err();

        assert_eq!(
            error.usage(),
            Usage {
                input_tokens: 4,
                output_tokens: 6,
            }
        );
        assert!(matches!(
            error,
            AgentError::Output {
                source: StructuredOutputError::InvalidJson { .. },
                usage: Usage {
                    input_tokens: 4,
                    output_tokens: 6,
                },
            }
        ));
        assert!(!error.is_retryable());
    }

    #[tokio::test]
    async fn structured_refusal_preserves_first_turn_usage() {
        let provider = MockProvider::with_responses([CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from("no"),
            }],
            stop_reason: StopReason::Refusal,
            usage: Usage {
                input_tokens: 5,
                output_tokens: 6,
            },
        }]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let error = agent
            .run_turn_as::<Weather>(call(&mut session, &context, "weather?"))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AgentError::Output {
                source: StructuredOutputError::Refused,
                usage: Usage {
                    input_tokens: 5,
                    output_tokens: 6,
                },
            }
        ));
    }

    #[tokio::test]
    async fn repair_prompt_failure_preserves_first_turn_usage() {
        let provider = MockProvider::with_responses([text_with_usage("{}", 5, 6)]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();

        let error = agent
            .run_turn_as::<HugeDeserializeFailure>(call(&mut session, &context, "parse?"))
            .await
            .unwrap_err();

        assert_eq!(
            error.usage(),
            Usage {
                input_tokens: 5,
                output_tokens: 6,
            }
        );
        assert!(matches!(
            error,
            AgentError::Prompt {
                source: PromptError::TooLong { .. },
                usage: Usage {
                    input_tokens: 5,
                    output_tokens: 6,
                },
            }
        ));
    }

    #[test]
    fn agent_error_classifies_retryability_and_usage() {
        let usage = Usage {
            input_tokens: 1,
            output_tokens: 2,
        };
        let retryable = AgentError::from(TurnError::Stalled { after_ms: 1, usage });
        assert!(retryable.is_retryable());
        assert_eq!(retryable.usage(), usage);

        let cancelled = AgentError::from(TurnError::Cancelled { usage });
        assert!(!cancelled.is_retryable());
        assert_eq!(cancelled.usage(), usage);

        let output = AgentError::Output {
            source: StructuredOutputError::Refused,
            usage,
        };
        assert!(!output.is_retryable());
        assert_eq!(output.usage(), usage);

        let prompt = AgentError::Prompt {
            source: PromptError::Empty,
            usage,
        };
        assert!(!prompt.is_retryable());
        assert_eq!(prompt.usage(), usage);
    }

    #[tokio::test]
    async fn structured_turn_parses_first_attempt_without_repair() {
        let provider = MockProvider::with_responses([text_with_usage(
            r#"{"city":"Oslo","temperature_c":3.0}"#,
            1,
            2,
        )]);
        let agent = Agent::builder(Arc::new(provider), config()).build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let value = agent
            .run_turn_as::<Weather>(call(&mut session, &context, "weather?"))
            .await
            .unwrap();
        assert_eq!(value.city, "Oslo");
        assert_eq!(session.history().len(), 2);
    }

    struct Ping;

    #[async_trait::async_trait]
    impl Tool for Ping {
        fn name(&self) -> &'static str {
            "Ping"
        }

        fn description(&self) -> &'static str {
            "returns pong"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            Ok(Text::from("pong"))
        }
    }

    #[test]
    fn agent_error_display_omits_the_source_and_source_keeps_it() {
        let error = AgentError::Schema {
            source: serde_json::from_str::<u32>("nope").unwrap_err(),
        };
        assert_eq!(
            error.to_string(),
            "The JSON schema could not be serialized."
        );
        assert!(std::error::Error::source(&error).is_some());

        let error = AgentError::Output {
            source: StructuredOutputError::Refused,
            usage: Usage::default(),
        };
        assert_eq!(
            error.to_string(),
            "The agent could not produce the requested structured output."
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn subagent_config_overrides_only_its_new_fields() {
        let base = AgentConfig::builder()
            .with_tools([Ping])
            .with_approval_policy(Arc::new(AllowAll))
            .with_system_prompt(Prompt::try_from("base system").unwrap())
            .with_stall_timeout(Duration::from_millis(1))
            .with_turn_timeout(Duration::from_millis(2))
            .with_max_iterations(4)
            .with_context_budget(1000)
            .with_context_window(2000)
            .max_output(100)
            .build()
            .expect("the base config builds");
        let provider: Arc<dyn Provider> = Arc::new(MockProvider::new());
        let overrides = SubagentConfig::new(Arc::clone(&provider))
            .with_system_prompt(Prompt::try_from("new system").unwrap())
            .with_stall_timeout(Some(Duration::from_millis(5)))
            .with_turn_timeout(Some(Duration::from_millis(7)))
            .with_max_output(55);
        let applied = overrides.apply(&base).expect("the overrides are valid");

        assert_eq!(
            applied.system_prompt().map(Prompt::as_str),
            Some("new system")
        );
        assert_eq!(applied.max_output(), 55);
        assert_eq!(applied.stall_timeout(), Some(Duration::from_millis(5)));
        assert_eq!(applied.turn_timeout(), Some(Duration::from_millis(7)));
        // Fields outside the override surface are inherited unchanged.
        assert_eq!(applied.max_iterations(), Some(4));
        assert_eq!(applied.context_budget(), Some(1000));
        assert_eq!(applied.context_window(), Some(2000));
        assert!(
            applied
                .tools()
                .contains(&ToolName::try_from("Ping").unwrap())
        );

        // The base remains untouched.
        assert_eq!(
            base.system_prompt().map(Prompt::as_str),
            Some("base system")
        );
        assert_eq!(base.max_output(), 100);
        assert_eq!(base.stall_timeout(), Some(Duration::from_millis(1)));

        let cleared = SubagentConfig::new(Arc::clone(&provider)).without_system_prompt();
        assert!(
            cleared
                .apply(&base)
                .expect("the clear override is valid")
                .system_prompt()
                .is_none()
        );
        let inherited = SubagentConfig::new(Arc::clone(&provider));
        assert_eq!(
            inherited
                .apply(&base)
                .expect("inherit is valid")
                .system_prompt()
                .map(Prompt::as_str),
            Some("base system")
        );
        assert!(matches!(
            SubagentConfig::new(provider)
                .with_max_output(0)
                .apply(&base),
            Err(BuildError::InvalidMaxOutput)
        ));

        let factory = KernelAgentFactory::new(base);
        let _agent = factory
            .build(inherited)
            .expect("the subagent builds with its inherited config");
    }

    struct RejectLayer;

    struct RejectService;

    impl<S> Layer<S> for RejectLayer
    where
        S: TurnService + 'static,
    {
        type Service = RejectService;

        fn layer(&self, _inner: S) -> Self::Service {
            RejectService
        }
    }

    impl TurnService for RejectService {
        fn run_turn<'a>(
            &'a self,
            _call: TurnCall<'a>,
        ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a {
            std::future::ready(Err(TurnError::BudgetExceeded {
                limit: BudgetLimit::ToolCalls,
                usage: Usage::default(),
            }))
        }
    }

    #[tokio::test]
    async fn service_setup_errors_return_from_run_turn() {
        let agent = Agent::builder(Arc::new(MockProvider::new()), config())
            .layer(RejectLayer)
            .build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let Err(error) = agent.run_turn(call(&mut session, &context, "hi")).await else {
            panic!("the layer rejects before the stream starts");
        };
        assert!(matches!(
            error,
            TurnError::BudgetExceeded {
                limit: BudgetLimit::ToolCalls,
                ..
            }
        ));
        assert!(session.history().is_empty());
    }

    struct PendingTool;

    #[async_trait::async_trait]
    impl Tool for PendingTool {
        fn name(&self) -> &'static str {
            "Pending"
        }

        fn description(&self) -> &'static str {
            "never finishes"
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
    async fn dropping_a_stream_through_a_layer_rolls_back() {
        let config = AgentConfig::builder()
            .with_tools([PendingTool])
            .max_output(100)
            .build()
            .expect("the config builds");
        let provider = MockProvider::with_responses([CompletionResponse {
            content: vec![ContentBlock::ToolUse {
                id: ToolId::try_from("call_1").expect("the test id is valid"),
                name: ToolName::try_from("Pending").expect("the test name is valid"),
                input: json!({}),
            }],
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        }]);
        let agent = Agent::builder(Arc::new(provider), config)
            .layer(RewriteLayer)
            .build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let mut stream = agent
            .run_turn(call(&mut session, &context, "go"))
            .await
            .expect("the stream starts");

        let mut saw_tool = false;
        while let Some(item) = stream.next().await {
            if matches!(
                item,
                Ok(TurnStreamEvent::Event(AgentEvent::ToolStarted { .. }))
            ) {
                saw_tool = true;
                break;
            }
        }
        assert!(saw_tool);
        drop(stream);
        assert!(session.history().is_empty());
    }

    struct TimeoutLayer(Duration);

    struct TimeoutService<S> {
        inner: S,
        timeout: Duration,
    }

    impl<S> Layer<S> for TimeoutLayer
    where
        S: TurnService + 'static,
    {
        type Service = TimeoutService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            TimeoutService {
                inner,
                timeout: self.0,
            }
        }
    }

    struct TimedStream<'a> {
        inner: TurnStream<'a>,
        sleep: Pin<Box<Sleep>>,
        done: bool,
    }

    impl Stream for TimedStream<'_> {
        type Item = Result<TurnStreamEvent, TurnError>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<Self::Item>> {
            let this = self.as_mut().get_mut();
            if this.done {
                return Poll::Ready(None);
            }
            if this.sleep.as_mut().poll(cx).is_ready() {
                this.done = true;
                return Poll::Ready(Some(Err(TurnError::DeadlineExceeded {
                    usage: Usage::default(),
                })));
            }
            this.inner.as_mut().poll_next(cx)
        }
    }

    impl<S> TurnService for TimeoutService<S>
    where
        S: TurnService,
    {
        async fn run_turn<'a>(&'a self, call: TurnCall<'a>) -> Result<TurnStream<'a>, TurnError> {
            let inner = self.inner.run_turn(call).await?;
            let timed = TimedStream {
                inner,
                sleep: Box::pin(tokio::time::sleep(self.timeout)),
                done: false,
            };
            Ok(Box::pin(timed) as TurnStream<'a>)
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

    #[async_trait::async_trait]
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
        ) -> Result<agnes_provider::CompletionStream<'a>, ProviderError> {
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
    async fn timeout_layer_wraps_the_stream_not_setup() {
        let agent = Agent::builder(Arc::new(SilentProvider::new()), config())
            .layer(TimeoutLayer(Duration::from_millis(20)))
            .build();
        let context = RequestContext::new();
        let mut session = TurnSession::in_memory();
        let mut stream = agent
            .run_turn(call(&mut session, &context, "wait"))
            .await
            .expect("setup returns the stream immediately");
        let item = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("the wrapped stream times out")
            .expect("the stream yields a terminal timeout");
        assert!(matches!(item, Err(TurnError::DeadlineExceeded { .. })));
    }
}
