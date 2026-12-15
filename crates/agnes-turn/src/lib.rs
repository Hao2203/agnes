//! Drives a single agent turn: request a completion, run any tools the model
//! asks for, feed the results back, and repeat until the model answers.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use agnes_history::EventLogError;
use agnes_message::{Prompt, Text, ToolId, ToolName};
use agnes_provider::{ModelId, Provider, ProviderError, StopReason, Usage};
use agnes_runtime::RequestContext;
use agnes_tool::ToolRegistry;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

mod clock;
mod downstream;
mod observer;
mod policy;
mod projection;
mod scan;
mod session;
mod stream;
mod summarizer;
mod summary;
mod turn;

pub use downstream::{
    COMPACTION_KIND, COMPACTION_VERSION, CompactionCheckpoint, USAGE_KIND, UsagePayload,
};
pub use observer::AgentEvent;
pub use policy::{
    ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeOutcome, MaterializeRequest,
    PolicyCapabilities, ProjectedEntry, ProjectedSource, Projection, RawHistoryPolicy,
    RestoreRequest, SeqRange, SummarizeError, SummarizeRequest, Summarizer, SummarizerHandle,
    Summary, Trigger,
};
pub(crate) use projection::Materialized;
pub use session::TurnSession;
pub use stream::{Layer, TurnCall, TurnService, TurnStream, TurnStreamEvent};
pub use summarizer::ProviderSummarizer;
pub use summary::SummaryHistoryPolicy;

/// Default cap on model round trips inside one turn.
///
/// Claude Code's `--max-turns` has no limit by default, so neither does the
/// engine; hosts that need a guard set one with
/// [`TurnEngine::with_max_iterations`].
pub const DEFAULT_MAX_ITERATIONS: Option<usize> = None;

/// Default cap on one tool result, in bytes.
///
/// A larger result is truncated at a character boundary before it is emitted,
/// recorded, or written to the log.
pub const DEFAULT_MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// Token and tool-call limits for one turn.
///
/// Both limits are optional and independent. A turn that exceeds either fails
/// with [`TurnError::BudgetExceeded`] and is rolled back like any other failed
/// turn. Tool side effects are not undone.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnBudget {
    /// Combined input and output tokens the whole turn may consume.
    pub max_total_tokens: Option<u64>,
    /// Number of tool calls the whole turn may make.
    pub max_tool_calls: Option<usize>,
}

/// Which turn budget was exhausted.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetLimit {
    /// [`TurnBudget::max_total_tokens`].
    Tokens,
    /// [`TurnBudget::max_tool_calls`].
    ToolCalls,
}

/// One tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Identifier assigned by the provider.
    pub id: ToolId,
    /// Name of the requested tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
}

/// The recorded outcome of one tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolCallRecord {
    /// Name of the invoked tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
    /// What the tool returned, or the error it reported.
    pub output: Text,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Whether `output` was shortened to fit the tool-result cap.
    pub truncated: bool,
}

/// The outcome of one full turn.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnResult {
    /// Text produced by the final model response.
    pub final_text: Text,
    /// Every tool invocation made during the turn, in order.
    pub tool_calls: Vec<ToolCallRecord>,
    /// Why the final response stopped.
    pub stop_reason: StopReason,
    /// Token usage summed over every provider round trip in the turn.
    pub usage: Usage,
}

impl fmt::Display for TurnResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.final_text.as_str())
    }
}

impl TurnResult {
    /// Parses the final response text as JSON into `T`.
    ///
    /// # Errors
    ///
    /// Returns [`StructuredOutputError::Refused`] or
    /// [`StructuredOutputError::Truncated`] when the stop reason means the
    /// output cannot match the schema, and
    /// [`StructuredOutputError::InvalidJson`] when the text cannot be decoded.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, StructuredOutputError> {
        match self.stop_reason {
            StopReason::Refusal => return Err(StructuredOutputError::Refused),
            StopReason::MaxTokens => return Err(StructuredOutputError::Truncated),
            _ => {}
        }
        serde_json::from_str(self.final_text.as_str()).map_err(|error| {
            StructuredOutputError::InvalidJson {
                message: Text::from(error.to_string()),
            }
        })
    }
}

/// Runs turns against a provider with a fixed token budget.
#[derive(Clone)]
pub struct TurnEngine {
    max_tokens: NonZeroU32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    turn_timeout: Option<Duration>,
    tool_timeout: Option<Duration>,
    max_tool_result_bytes: usize,
    turn_budget: TurnBudget,
    model: Option<ModelId>,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl fmt::Debug for TurnEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnEngine")
            .field("max_tokens", &self.max_tokens)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("turn_budget", &self.turn_budget)
            .field("model", &self.model)
            .field("history_policy", &self.history_policy)
            .field("has_summarizer", &self.summarizer.is_some())
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish()
    }
}

impl TurnEngine {
    /// Creates an engine.
    #[must_use]
    pub fn new(max_tokens: NonZeroU32) -> Self {
        Self {
            max_tokens,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            stall_timeout: None,
            turn_timeout: None,
            tool_timeout: None,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            turn_budget: TurnBudget::default(),
            model: None,
            history_policy: HistoryPolicyHandle::new(RawHistoryPolicy),
            summarizer: None,
            context_budget: None,
            context_window: None,
        }
    }

    /// Uses `model` for every request instead of the provider's own model.
    ///
    /// `None` clears the override.
    #[must_use]
    pub fn with_model(mut self, model: Option<ModelId>) -> Self {
        self.model = model;
        self
    }

    /// Overrides the round-trip cap.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = Some(max_iterations);
        self
    }

    /// Removes the round-trip cap.
    #[must_use]
    pub fn without_max_iterations(mut self) -> Self {
        self.max_iterations = None;
        self
    }

    /// Uses `policy` to restore and materialize the read model.
    #[must_use]
    pub fn with_history_policy(mut self, policy: HistoryPolicyHandle) -> Self {
        self.history_policy = policy;
        self
    }

    /// Offers `summarizer` to the context policy.
    #[must_use]
    pub fn with_summarizer(mut self, summarizer: SummarizerHandle) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    /// Aborts a provider response that makes no progress within `timeout`.
    ///
    /// Progress means any [`agnes_provider::StreamEvent`] from
    /// [`Provider::complete_stream`], either text or a keep-alive. The timer
    /// restarts on every event, so it bounds the gap between events rather
    /// than the whole response. A gap longer than `timeout` returns
    /// [`TurnError::Stalled`].
    ///
    /// The default [`Provider::complete_stream`] implementation reports
    /// progress only once the whole response is ready, so for providers that
    /// do not stream this acts as a per-round-trip time limit. A zero timeout
    /// stalls unless the next event is already available.
    #[must_use]
    pub fn with_stall_timeout(mut self, timeout: Duration) -> Self {
        self.stall_timeout = Some(timeout);
        self
    }

    /// Caps the total wall-clock time of one turn.
    ///
    /// The effective deadline is the earlier of this limit and the
    /// [`RequestContext::deadline`] passed to [`TurnEngine::run`]. A turn that
    /// passes it fails with [`TurnError::DeadlineExceeded`] and is rolled back.
    #[must_use]
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = Some(timeout);
        self
    }

    /// Caps one tool execution.
    ///
    /// A tool that exceeds this limit reports a timeout to the model as an
    /// error tool result; the turn continues. The turn deadline still aborts
    /// the whole turn.
    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = Some(timeout);
        self
    }

    /// Sets the byte cap for one tool result.
    ///
    /// Output above the cap is cut at a character boundary and suffixed with a
    /// truncation marker before it reaches the model or the event log.
    #[must_use]
    pub fn with_max_tool_result_bytes(mut self, limit: usize) -> Self {
        self.max_tool_result_bytes = limit;
        self
    }

    /// Sets the token and tool-call limits for one turn.
    #[must_use]
    pub fn with_turn_budget(mut self, budget: TurnBudget) -> Self {
        self.turn_budget = budget;
        self
    }

    /// The earliest instant at which the turn must stop.
    ///
    /// Combines the caller's deadline with this engine's turn timeout.
    #[must_use]
    pub fn effective_deadline(&self, context: &RequestContext) -> Option<std::time::Instant> {
        let turn_deadline = self
            .turn_timeout
            .and_then(|timeout| std::time::Instant::now().checked_add(timeout));
        match (context.deadline(), turn_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
            (None, None) => None,
        }
    }

    fn check_token_budget(&self, usage: Usage) -> Result<(), TurnError> {
        let Some(limit) = self.turn_budget.max_total_tokens else {
            return Ok(());
        };
        let total = u64::from(usage.input_tokens) + u64::from(usage.output_tokens);
        if total > limit {
            return Err(TurnError::BudgetExceeded {
                limit: BudgetLimit::Tokens,
                usage,
            });
        }
        Ok(())
    }

    /// Sets the input-token budget used for `BudgetPressure`.
    ///
    /// `None` disables explicit budgeting; [`TurnEngine::with_context_window`]
    /// can still provide an implicit budget.
    #[must_use]
    pub fn with_context_budget(mut self, context_budget: Option<u64>) -> Self {
        self.context_budget = context_budget;
        self
    }

    /// Sets the model context window used to derive an implicit budget.
    ///
    /// The implicit budget is `window - max_tokens`, so output tokens are
    /// reserved. J1b does not run a tokenizer; pressure compares the latest
    /// provider-reported input tokens against this budget.
    #[must_use]
    pub fn with_context_window(mut self, context_window: Option<u64>) -> Self {
        self.context_window = context_window;
        self
    }

    /// The effective input-token budget, if one is configured.
    #[must_use]
    pub fn context_budget(&self) -> Option<u64> {
        self.context_budget.or_else(|| {
            self.context_window
                .map(|window| window.saturating_sub(u64::from(self.max_tokens.get())))
        })
    }

    /// The model context window, if one is configured.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    fn under_pressure(&self, last_input_tokens: Option<u64>) -> bool {
        policy::under_pressure(
            self.context_budget(),
            self.context_window(),
            self.max_tokens.get(),
            last_input_tokens,
        )
    }

    /// The per-response output token budget.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens.get()
    }

    /// The round-trip cap, or `None` when the turn may run until the model
    /// answers.
    #[must_use]
    pub fn max_iterations(&self) -> Option<usize> {
        self.max_iterations
    }

    /// The maximum gap between provider events, if one is enforced.
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.stall_timeout
    }

    /// Runs one turn, appending every fact to `session`'s event log.
    ///
    /// The loop stops when the model answers without requesting tools, when
    /// the provider fails, or after the cap set by
    /// [`TurnEngine::with_max_iterations`]. There is no cap by default.
    ///
    /// `context` carries tracing, deadlines, cancellation, and host extensions.
    /// Tools, approval policies, observers, and context policies all receive
    /// the same value.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError::Provider`] when the backend fails,
    /// [`TurnError::Stalled`] when a streamed response stops making progress,
    /// [`TurnError::TooManyIterations`] when the model keeps calling tools
    /// without producing a final answer, [`TurnError::Store`] when the event
    /// log cannot be written, and [`TurnError::Context`] when the history
    /// policy cannot materialize the read model.
    pub async fn run<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        session: &mut TurnSession,
        context: &RequestContext,
        system: Option<&Prompt>,
        prompt: &Prompt,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.run_with_schema(provider, tools, session, context, system, prompt, None)
            .await
    }

    /// Runs one turn and, when `output_schema` is set, asks the provider to
    /// constrain the final response to that JSON Schema.
    ///
    /// The schema is sent with every request in the tool loop, so intermediate
    /// tool calls stay available while the final answer remains constrained.
    ///
    /// # Errors
    ///
    /// Same as [`TurnEngine::run`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the turn API threads the request context, system prompt, and output schema explicitly"
    )]
    pub async fn run_with_schema<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        session: &mut TurnSession,
        context: &RequestContext,
        system: Option<&Prompt>,
        prompt: &Prompt,
        output_schema: Option<&Value>,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        turn::run(
            self,
            provider,
            tools,
            session,
            context,
            turn::TurnInput {
                system,
                prompt,
                output_schema,
            },
        )
        .await
    }

    /// Runs one turn and returns its event stream.
    ///
    /// The returned stream borrows only the session and context, never the
    /// engine or provider, so callers may drop the service handle while the
    /// stream is alive.
    #[expect(
        clippy::too_many_arguments,
        reason = "the stream entry point takes owned components plus the borrowed call"
    )]
    pub fn run_stream<'a>(
        self,
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        session: &'a mut TurnSession,
        context: &'a RequestContext,
        system: Option<Prompt>,
        prompt: Prompt,
        output_schema: Option<Value>,
    ) -> TurnStream<'a> {
        turn::run_stream(
            self,
            provider,
            tools,
            session,
            context,
            system,
            prompt,
            output_schema,
        )
    }
}

/// Failures returned when parsing a structured turn result.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum StructuredOutputError {
    /// The model declined the request.
    #[error("model refused the request")]
    Refused,
    /// The output token budget was exhausted before the JSON was complete.
    #[error("output was truncated by max_tokens")]
    Truncated,
    /// The final text was not JSON of the requested shape.
    #[error("model output did not match the schema: {message}")]
    InvalidJson {
        /// The decoding failure.
        message: Text,
    },
}

/// Failures that abort a turn.
///
/// Every variant carries the token usage accumulated before the failure, so
/// callers can account for work the backend already performed.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum TurnError {
    /// The provider could not complete the request.
    #[error("provider error: {source}")]
    Provider {
        /// The underlying provider failure.
        #[source]
        source: ProviderError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// A streamed response made no progress within the configured timeout.
    #[error("provider stream made no progress for {after_ms} ms")]
    Stalled {
        /// The configured stall timeout in milliseconds.
        after_ms: u64,
        /// Tokens consumed before the stall.
        usage: Usage,
    },
    /// The model kept requesting tools without finishing.
    #[error("gave up after {limit} model round trips without a final answer")]
    TooManyIterations {
        /// The configured round-trip cap.
        limit: usize,
        /// Tokens consumed by the abandoned turn.
        usage: Usage,
    },
    /// The model reached the per-response token budget before finishing a
    /// plain-text answer.
    #[error("output was truncated by max_tokens")]
    Truncated {
        /// Tokens consumed before the truncation.
        usage: Usage,
    },
    /// The turn deadline expired before the turn finished.
    #[error("turn deadline exceeded")]
    DeadlineExceeded {
        /// Tokens consumed before the deadline.
        usage: Usage,
    },
    /// The caller cancelled the turn.
    #[error("turn was cancelled")]
    Cancelled {
        /// Tokens consumed before cancellation.
        usage: Usage,
    },
    /// A turn budget was exhausted.
    #[error("turn budget exceeded: {limit:?}")]
    BudgetExceeded {
        /// Which budget ran out.
        limit: BudgetLimit,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// The event log could not be written or read.
    #[error("event store error: {source}")]
    Store {
        /// The underlying store failure.
        #[source]
        source: EventLogError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// The context policy could not materialize a read model.
    #[error("context error: {source}")]
    Context {
        /// The underlying policy or store failure.
        #[source]
        source: ContextError,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// A turn stream ended without a terminal result or error.
    #[error("turn stream ended without a result")]
    Incomplete {
        /// Tokens consumed before the stream ended.
        usage: Usage,
    },
}

impl TurnError {
    /// Token usage accumulated before the failure.
    #[must_use]
    pub fn usage(&self) -> Usage {
        match self {
            Self::Provider { usage, .. }
            | Self::Stalled { usage, .. }
            | Self::TooManyIterations { usage, .. }
            | Self::Truncated { usage }
            | Self::DeadlineExceeded { usage }
            | Self::Cancelled { usage }
            | Self::BudgetExceeded { usage, .. }
            | Self::Store { usage, .. }
            | Self::Context { usage, .. }
            | Self::Incomplete { usage } => *usage,
        }
    }

    /// Adds usage accumulated before this failure, keeping the same error.
    ///
    /// A structured repair turn uses this so the first attempt's tokens are
    /// not lost when the repair itself fails.
    #[must_use]
    pub fn with_added_usage(mut self, extra: Usage) -> Self {
        match &mut self {
            Self::Provider { usage, .. }
            | Self::Stalled { usage, .. }
            | Self::TooManyIterations { usage, .. }
            | Self::Truncated { usage }
            | Self::DeadlineExceeded { usage }
            | Self::Cancelled { usage }
            | Self::BudgetExceeded { usage, .. }
            | Self::Store { usage, .. }
            | Self::Context { usage, .. }
            | Self::Incomplete { usage } => *usage += extra,
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::{ContentBlock, Message, Prompt, Text, ToolId, ToolName};
    use agnes_provider::{
        CompletionRequest, CompletionResponse, CompletionStream, MockProvider, ModelId, Provider,
        ProviderError, ProviderKind, StopReason, StreamEvent, Usage,
    };

    use agnes_runtime::{Cancellation, RequestContext};
    use agnes_tool::{Approval, ApprovalPolicy, ApprovalRequest, Tool, ToolAccess, ToolError};
    use async_trait::async_trait;
    use futures_util::{StreamExt, stream};
    use serde_json::{Value, json};

    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use agnes_history::{
        EntrySource, Event, EventLogError, EventReader, EventReaderHandle, EventStream,
        EventWriter, EventWriterHandle, History, InMemoryEventLog, Seq,
    };
    use agnes_message::Role;

    use crate::downstream::{USAGE_KIND, UsagePayload};

    use super::{
        AgentEvent, BudgetLimit, ContextError, HistoryPolicy, HistoryPolicyHandle,
        MaterializeOutcome, MaterializeRequest, PolicyCapabilities, ProjectedEntry,
        ProjectedSource, Projection, RawHistoryPolicy, RestoreRequest, SeqRange, SummarizeError,
        SummarizeRequest, Summarizer, SummarizerHandle, Summary, SummaryHistoryPolicy,
        ToolRegistry, Trigger, TurnBudget, TurnEngine, TurnError, TurnResult, TurnSession,
        TurnStreamEvent,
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
        while let Some(item) = stream.next().await {
            match item {
                Ok(TurnStreamEvent::Event(event)) => events.push(event),
                Ok(TurnStreamEvent::Finished(result)) => return (events, Ok(result)),
                Err(error) => return (events, Err(error)),
            }
        }
        panic!("turn stream ended without a terminal item");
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
        async fn decide(
            &self,
            _context: &RequestContext,
            request: ApprovalRequest<'_>,
        ) -> Approval {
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

    fn engine(max_iterations: usize) -> TurnEngine {
        TurnEngine::new(NonZeroU32::new(100).unwrap()).with_max_iterations(max_iterations)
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
                message: Text::from("connection reset"),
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

    #[tokio::test]
    async fn stall_detection_aborts_a_silent_stream() {
        let provider = StallingProvider::new();
        let tools = ToolRegistry::new(std::iter::empty::<Echo>()).unwrap();
        let mut session = TurnSession::in_memory();
        let prompt = Prompt::try_from("say something").unwrap();

        let engine = engine(16).with_stall_timeout(Duration::from_millis(20));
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

        let engine = engine(16).with_stall_timeout(Duration::from_millis(20));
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

        let engine = engine(16).with_stall_timeout(Duration::from_millis(50));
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
        let engine = TurnEngine::new(NonZeroU32::new(100).unwrap());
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
        let engine = TurnEngine::new(NonZeroU32::new(16).unwrap());
        assert_eq!(engine.context_budget(), None);
        assert!(!engine.under_pressure(Some(u64::MAX)));

        let engine = engine.with_context_window(Some(100));
        assert_eq!(engine.context_budget(), Some(84));
        assert!(!engine.under_pressure(Some(83)));
        assert!(engine.under_pressure(Some(84)));

        let engine = engine.with_context_budget(Some(50));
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
                    message: Text::from("offline"),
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
                Event::Downstream(downstream)
                    if downstream.kind.as_str() == crate::COMPACTION_KIND =>
                {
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
        let engine = TurnEngine::new(NonZeroU32::new(128).unwrap())
            .with_context_budget(Some(50))
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer);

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
        let engine = TurnEngine::new(NonZeroU32::new(128).unwrap())
            .with_context_budget(Some(50))
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider));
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
        let engine = TurnEngine::new(NonZeroU32::new(128).unwrap())
            .with_context_budget(Some(50))
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider));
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
        let provider =
            CompactingProvider::failing_after(vec![text_response("first answer"), tool_use]);
        let tools = ToolRegistry::new([Echo]).unwrap();
        let mut session = TurnSession::in_memory();
        let engine = TurnEngine::new(NonZeroU32::new(128).unwrap())
            .with_context_budget(Some(50))
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider));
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
        let mut session =
            TurnSession::new(EventReaderHandle::new(log), EventWriterHandle::new(writer));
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
        let context =
            RequestContext::new().with_deadline(Instant::now() + Duration::from_millis(20));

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

        let result = engine(4)
            .with_tool_timeout(Duration::from_millis(10))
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

        let result = engine(4)
            .with_max_tool_result_bytes(8)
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

        let error = engine(4)
            .with_turn_budget(TurnBudget {
                max_total_tokens: Some(5),
                max_tool_calls: None,
            })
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

        let error = engine(4)
            .with_turn_budget(TurnBudget {
                max_total_tokens: None,
                max_tool_calls: Some(1),
            })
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
        let engine = engine(16)
            .with_stall_timeout(Duration::from_millis(40))
            .with_turn_timeout(Duration::from_millis(50));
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
        let context =
            RequestContext::new().with_deadline(Instant::now() + Duration::from_millis(80));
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
        let engine = engine(16).with_stall_timeout(Duration::from_millis(20));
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
        let provider =
            MockProvider::with_responses([tool_use_response("call_1", "Block", json!({}))]);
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
        let engine = engine(16).with_stall_timeout(Duration::from_millis(20));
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
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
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
        let first_engine =
            engine(3).with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
                seen: Arc::clone(&seen),
            }));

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
        let second_engine =
            engine(2).with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
                seen: Arc::clone(&seen),
            }));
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
        let engine =
            engine(4).with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
                seen: Arc::clone(&seen),
            }));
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
        let engine = engine(4)
            .with_turn_timeout(Duration::ZERO)
            .with_history_policy(HistoryPolicyHandle::new(RecordingRequestsPolicy {
                seen: Arc::clone(&seen),
            }));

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
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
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
        let engine = engine(4)
            .with_turn_timeout(Duration::MAX)
            .with_history_policy(HistoryPolicyHandle::new(DeadlineRecordingPolicy {
                deadline: Arc::clone(&deadline),
            }));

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
        ) -> impl std::future::Future<Output = Result<MaterializeOutcome, ContextError>> + Send
        {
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
        let engine = engine(4)
            .with_history_policy(HistoryPolicyHandle::new(NoopPolicy))
            .with_summarizer(summarizer);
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
        let engine = TurnEngine::new(NonZeroU32::new(128).unwrap())
            .with_context_budget(Some(50))
            .with_history_policy(HistoryPolicyHandle::new(SummaryHistoryPolicy))
            .with_summarizer(summarizer_for(&provider));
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
        let first_engine = engine(4)
            .with_history_policy(HistoryPolicyHandle::new(BeforeRequestUsagePolicy))
            .with_summarizer(summarizer.clone())
            .with_turn_budget(TurnBudget {
                max_total_tokens: Some(100),
                max_tool_calls: None,
            });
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
                    serde_json::from_value(downstream.payload.clone())
                        .expect("usage payload decodes"),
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
        let second_engine = engine(4)
            .with_history_policy(HistoryPolicyHandle::new(BeforeRequestUsagePolicy))
            .with_summarizer(summarizer)
            .with_turn_budget(TurnBudget {
                max_total_tokens: Some(8),
                max_tool_calls: None,
            });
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
        let engine = engine(4).with_history_policy(HistoryPolicyHandle::new(CurrentTurnPolicy {
            opt_in: matches!(opt_in, OptIn::Yes),
            case,
        }));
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
        let engine =
            engine(4).with_history_policy(HistoryPolicyHandle::new(RewriteToolResultsPolicy));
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
                    if let Some(turn) = open.take() {
                        if turn.start == turn_start {
                            committed.extend(turn.entries);
                            if turn.checkpoint_seen {
                                latest = match turn.checkpoint {
                                    Some((seq, checkpoint)) => CustomLatest::Valid(seq, checkpoint),
                                    None => CustomLatest::Invalid,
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
                    if downstream.kind.as_str() == CUSTOM_CHECKPOINT_KIND {
                        if let Some(turn) = &mut open {
                            turn.checkpoint_seen = true;
                            turn.checkpoint =
                                parse_custom_checkpoint(&downstream.payload, stored.seq)
                                    .map(|parsed| (stored.seq, parsed));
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
            let superseded: Vec<SeqRange> =
                current_turn_tool_result_seqs(reader, request.turn_start)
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
            let payload =
                serde_json::to_value(&checkpoint).map_err(|error| ContextError::Policy {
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
        let engine =
            engine(4).with_history_policy(HistoryPolicyHandle::new(CustomCheckpointPolicy));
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
}
