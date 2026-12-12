//! Provider-independent agent configuration and one-shot execution.
//!
//! An [`AgentSpec`] is the reusable part of an agent: system prompt, tools,
//! skills, and token limits. [`AgentSpec::run_once`] gives every invocation a
//! fresh [`History`], which is what workflow subagents need; [`Agent`] keeps a
//! history across turns for interactive sessions.
//!
//! [`Agent`]: crate::Agent

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use agnes_history::History;
use agnes_message::{Prompt, Text};
use agnes_provider::Provider;
use agnes_skill::SkillSet;
use agnes_tool::{Approver, Tool, ToolRegistry};
use agnes_turn::{
    DEFAULT_MAX_ITERATIONS, HistoryPolicyHandle, RawHistoryPolicy, StructuredOutputError,
    SummarizerHandle, TurnEngine, TurnError, TurnObserver, TurnResult, TurnSession,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    AgentError, BuildError, DEFAULT_MAX_OUTPUT, StructuredTurn, composed_system_prompt,
    repair_prompt, schema, skill_tool,
};

/// The result of a one-shot agent turn, including the history it produced.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRun {
    /// The turn outcome, including tool calls and token usage.
    pub result: TurnResult,
    /// The messages produced by this isolated run.
    pub history: History,
}

/// The result of a one-shot structured turn.
#[derive(Debug, Clone, PartialEq)]
pub struct StructuredAgentRun<T> {
    /// The value parsed from the final model response.
    pub value: T,
    /// The full turn, including tool calls and token usage.
    pub result: TurnResult,
    /// The messages produced by this isolated run.
    pub history: History,
}

/// The reusable, provider-independent configuration of an agent.
#[derive(Clone)]
pub struct AgentSpec {
    system_prompt: Option<Prompt>,
    tools: ToolRegistry,
    skills: SkillSet,
    max_output: NonZeroU32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    observer: Option<Arc<dyn TurnObserver>>,
    approver: Option<Arc<dyn Approver>>,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl fmt::Debug for AgentSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSpec")
            .field("system_prompt", &self.system_prompt)
            .field("tools", &self.tools)
            .field("skills", &self.skills)
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("has_observer", &self.observer.is_some())
            .field("has_approver", &self.approver.is_some())
            .field("history_policy", &self.history_policy)
            .field("summarizer", &self.summarizer)
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish()
    }
}

impl AgentSpec {
    /// Creates a builder for a provider-independent spec.
    #[must_use]
    pub fn builder() -> AgentSpecBuilder {
        AgentSpecBuilder::new()
    }

    /// The composed system prompt, including the skill catalog when present.
    #[must_use]
    pub fn system_prompt(&self) -> Option<&Prompt> {
        self.system_prompt.as_ref()
    }

    /// The registered tools, including the `Skill` tool when skills are present.
    #[must_use]
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// The skills available to the agent.
    #[must_use]
    pub fn skills(&self) -> &SkillSet {
        &self.skills
    }

    /// The per-response output token budget.
    #[must_use]
    pub fn max_output(&self) -> u32 {
        self.max_output.get()
    }

    /// The round-trip cap for one turn, or `None` when uncapped.
    #[must_use]
    pub fn max_iterations(&self) -> Option<usize> {
        self.max_iterations
    }

    /// The maximum gap between streamed provider events, if one is enforced.
    ///
    /// See [`TurnEngine::with_stall_timeout`] for the semantics.
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.stall_timeout
    }

    /// The context policy new sessions start with.
    #[must_use]
    pub fn history_policy(&self) -> &HistoryPolicyHandle {
        &self.history_policy
    }

    /// Returns a copy whose fresh sessions use `policy`.
    #[must_use]
    pub fn with_history_policy(&self, policy: HistoryPolicyHandle) -> Self {
        Self {
            history_policy: policy,
            ..self.clone()
        }
    }

    /// The summarizer context policies may use, if any.
    #[must_use]
    pub fn summarizer(&self) -> Option<&SummarizerHandle> {
        self.summarizer.as_ref()
    }

    /// Returns a copy whose fresh sessions offer `summarizer` to the context
    /// policy.
    #[must_use]
    pub fn with_summarizer(&self, summarizer: SummarizerHandle) -> Self {
        Self {
            summarizer: Some(summarizer),
            ..self.clone()
        }
    }

    /// The explicit input-token budget for one request context, if any.
    ///
    /// When set, context policies compact once the last provider response
    /// reported at least this many input tokens.
    #[must_use]
    pub fn context_budget(&self) -> Option<u64> {
        self.context_budget
    }

    /// The provider's total context window, if known.
    ///
    /// Without an explicit budget, the implicit budget is this window minus
    /// the per-response output budget.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    /// Returns a copy with a different explicit context budget.
    ///
    /// `None` falls back to the implicit budget derived from the context
    /// window.
    #[must_use]
    pub fn with_context_budget(&self, budget: Option<u64>) -> Self {
        Self {
            context_budget: budget,
            ..self.clone()
        }
    }

    /// Returns a copy with a different total context window.
    ///
    /// `None` disables the implicit budget.
    #[must_use]
    pub fn with_context_window(&self, window: Option<u64>) -> Self {
        Self {
            context_window: window,
            ..self.clone()
        }
    }

    /// The observer this spec reports to, if any.
    ///
    /// A host that needs to wrap the observer can forward to it, preserving
    /// the events the spec was configured to emit.
    #[must_use]
    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    /// Returns a copy with a different stall timeout.
    ///
    /// `None` disables stall detection.
    #[must_use]
    pub fn with_stall_timeout(&self, stall_timeout: Option<Duration>) -> Self {
        Self {
            stall_timeout,
            ..self.clone()
        }
    }

    /// Returns a copy that reports turn progress to `observer`.
    ///
    /// A later call replaces the observer.
    #[must_use]
    pub fn with_observer(&self, observer: Arc<dyn TurnObserver>) -> Self {
        Self {
            observer: Some(observer),
            ..self.clone()
        }
    }

    /// Returns a copy that asks `approver` before running a tool that requires
    /// approval.
    ///
    /// A later call replaces the approver. Without one, such tools are denied.
    #[must_use]
    pub fn with_approver(&self, approver: Arc<dyn Approver>) -> Self {
        Self {
            approver: Some(approver),
            ..self.clone()
        }
    }

    /// Returns a copy with a different base system prompt.
    ///
    /// The skill catalog is recomposed onto the new prompt.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the composed prompt is too long.
    pub fn with_system_prompt(&self, prompt: Option<&Prompt>) -> Result<Self, BuildError> {
        let system_prompt = composed_system_prompt(prompt, &self.skills)?;
        Ok(Self {
            system_prompt,
            ..self.clone()
        })
    }

    /// Returns a copy with a different output token budget.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError::InvalidMaxOutput`] when `max_output` is zero.
    pub fn with_max_output(&self, max_output: u32) -> Result<Self, BuildError> {
        let max_output = NonZeroU32::new(max_output).ok_or(BuildError::InvalidMaxOutput)?;
        Ok(Self {
            max_output,
            ..self.clone()
        })
    }

    /// Returns a copy with a different round-trip cap.
    #[must_use = "the derived spec is the result"]
    pub fn with_max_iterations(&self, max_iterations: usize) -> Self {
        Self {
            max_iterations: Some(max_iterations),
            ..self.clone()
        }
    }

    /// Returns a copy with no round-trip cap.
    #[must_use = "the derived spec is the result"]
    pub fn without_max_iterations(&self) -> Self {
        Self {
            max_iterations: None,
            ..self.clone()
        }
    }

    fn fresh_session(&self) -> TurnSession {
        let session = TurnSession::in_memory_with_policy(self.history_policy.clone());
        match &self.summarizer {
            Some(summarizer) => session.with_summarizer(summarizer.clone()),
            None => session,
        }
    }

    fn engine(&self) -> TurnEngine {
        let engine = TurnEngine::new(self.max_output);
        let engine = match self.max_iterations {
            Some(max_iterations) => engine.with_max_iterations(max_iterations),
            None => engine,
        };
        let engine = match self.stall_timeout {
            Some(timeout) => engine.with_stall_timeout(timeout),
            None => engine,
        };
        let engine = engine.with_context_budget(self.context_budget);
        let engine = engine.with_context_window(self.context_window);
        let engine = match &self.observer {
            Some(observer) => engine.with_observer(Arc::clone(observer)),
            None => engine,
        };
        match &self.approver {
            Some(approver) => engine.with_approver(Arc::clone(approver)),
            None => engine,
        }
    }

    /// Runs one turn with a fresh history and returns that history.
    ///
    /// This is the primitive workflow subagents use: nothing from a previous
    /// invocation leaks into the new one.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError::Provider`] when the backend fails and
    /// [`TurnError::TooManyIterations`] when the model keeps calling tools
    /// without producing a final answer.
    pub async fn run_once<P>(&self, provider: &P, prompt: Prompt) -> Result<AgentRun, TurnError>
    where
        P: Provider + ?Sized,
    {
        let mut session = self.fresh_session();
        let result = self
            .run_with_session(provider, &mut session, prompt)
            .await?;
        Ok(AgentRun {
            result,
            history: session.into_history(),
        })
    }

    /// Runs one structured turn with a fresh history and returns that history.
    ///
    /// # Errors
    ///
    /// Same as [`crate::Agent::run_turn_as`], plus the turn failures described
    /// by [`TurnError`].
    pub async fn run_once_as<T, P>(
        &self,
        provider: &P,
        prompt: Prompt,
    ) -> Result<StructuredAgentRun<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
        P: Provider + ?Sized,
    {
        let mut session = self.fresh_session();
        let turn = self
            .run_as_with_session(provider, &mut session, prompt)
            .await?;
        Ok(StructuredAgentRun {
            value: turn.value,
            result: turn.result,
            history: session.into_history(),
        })
    }

    /// Runs one structured turn with a caller-supplied schema and a fresh
    /// history.
    ///
    /// # Errors
    ///
    /// Same as [`crate::Agent::run_turn_with_schema`], plus the turn failures
    /// described by [`TurnError`].
    pub async fn run_once_with_schema<T, P>(
        &self,
        provider: &P,
        prompt: Prompt,
        schema: Value,
    ) -> Result<StructuredAgentRun<T>, AgentError>
    where
        T: DeserializeOwned,
        P: Provider + ?Sized,
    {
        let mut session = self.fresh_session();
        let turn = self
            .run_with_schema_into_session(provider, &mut session, prompt, schema)
            .await?;
        Ok(StructuredAgentRun {
            value: turn.value,
            result: turn.result,
            history: session.into_history(),
        })
    }

    pub(crate) async fn run_with_session<P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.engine()
            .run(
                provider,
                &self.tools,
                session,
                self.system_prompt.as_ref(),
                &prompt,
            )
            .await
    }

    pub(crate) async fn run_as_with_session<T, P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
        P: Provider + ?Sized,
    {
        let schema = schema::for_type::<T>().map_err(|error| AgentError::Schema {
            message: Text::from(error.to_string()),
        })?;
        let result = self
            .run_structured(provider, session, prompt, &schema)
            .await?;
        let first_usage = result.usage;
        match result.parse::<T>() {
            Ok(value) => Ok(StructuredTurn { value, result }),
            Err(StructuredOutputError::InvalidJson { message }) => {
                let repair = repair_prompt(message.as_str())?;
                let mut result = self
                    .run_structured(provider, session, repair, &schema)
                    .await
                    .map_err(|error| error.with_added_usage(first_usage))?;
                // A repair turn runs in the same session; report both turns'
                // token usage so callers do not lose the first attempt.
                result.usage += first_usage;
                let value = result.parse::<T>()?;
                Ok(StructuredTurn { value, result })
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn run_with_schema_into_session<T, P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
        mut schema: Value,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned,
        P: Provider + ?Sized,
    {
        schema::sanitize(&mut schema);
        let result = self
            .run_structured(provider, session, prompt, &schema)
            .await?;
        let value = result.parse::<T>()?;
        Ok(StructuredTurn { value, result })
    }

    async fn run_structured<P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
        schema: &Value,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.engine()
            .run_with_schema(
                provider,
                &self.tools,
                session,
                self.system_prompt.as_ref(),
                &prompt,
                Some(schema),
            )
            .await
    }
}

/// Builds an [`AgentSpec`] without constructing a provider.
pub struct AgentSpecBuilder {
    system_prompt: Option<Prompt>,
    tools: Vec<Arc<dyn Tool>>,
    skills: SkillSet,
    max_output: u32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    observer: Option<Arc<dyn TurnObserver>>,
    approver: Option<Arc<dyn Approver>>,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl AgentSpecBuilder {
    /// Creates a builder with no tools, no skills, and the default output
    /// budget.
    #[must_use]
    pub fn new() -> Self {
        Self {
            system_prompt: None,
            tools: Vec::new(),
            skills: SkillSet::default(),
            max_output: DEFAULT_MAX_OUTPUT,
            max_iterations: None,
            stall_timeout: None,
            observer: None,
            approver: None,
            history_policy: HistoryPolicyHandle::new(RawHistoryPolicy),
            summarizer: None,
            context_budget: None,
            context_window: None,
        }
    }

    /// Adds tools the model may call, in the given order.
    #[must_use]
    pub fn with_tools<I, T>(self, tools: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Tool + 'static,
    {
        self.with_shared_tools(
            tools
                .into_iter()
                .map(|tool| Arc::new(tool) as Arc<dyn Tool>),
        )
    }

    /// Adds tools that are already shared.
    ///
    /// This is the entry point for dynamically filtered registries.
    #[must_use]
    pub fn with_shared_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Arc<dyn Tool>>,
    {
        self.tools.extend(tools);
        self
    }

    /// Sets the base system prompt.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.system_prompt = Some(prompt);
        self
    }

    /// Provides skills the model can load on demand.
    #[must_use]
    pub fn with_skills(mut self, skills: SkillSet) -> Self {
        self.skills = skills;
        self
    }

    /// Sets the per-response output token budget.
    #[must_use]
    pub fn max_output(mut self, max_output: u32) -> Self {
        self.max_output = max_output;
        self
    }

    /// Sets the round-trip cap for one turn.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = Some(max_iterations);
        self
    }

    /// Sets the maximum gap between streamed provider events.
    #[must_use]
    pub fn with_stall_timeout(mut self, stall_timeout: Duration) -> Self {
        self.stall_timeout = Some(stall_timeout);
        self
    }

    /// Reports turn progress to `observer`.
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Asks `approver` before running a tool that requires approval.
    #[must_use]
    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Sets the context policy fresh sessions start with.
    #[must_use]
    pub fn with_history_policy(mut self, policy: HistoryPolicyHandle) -> Self {
        self.history_policy = policy;
        self
    }

    /// Sets the summarizer context policies may use.
    #[must_use]
    pub fn with_summarizer(mut self, summarizer: SummarizerHandle) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    /// Sets the explicit input-token budget for one request context.
    #[must_use]
    pub fn with_context_budget(mut self, budget: u64) -> Self {
        self.context_budget = Some(budget);
        self
    }

    /// Sets the provider's total context window in tokens.
    #[must_use]
    pub fn with_context_window(mut self, window: u64) -> Self {
        self.context_window = Some(window);
        self
    }

    /// Validates the configuration and builds the spec.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the output budget is zero, a tool name is
    /// invalid or duplicated, or the composed system prompt is too long.
    pub fn build(self) -> Result<AgentSpec, BuildError> {
        let max_tokens = NonZeroU32::new(self.max_output).ok_or(BuildError::InvalidMaxOutput)?;
        let system_prompt = composed_system_prompt(self.system_prompt.as_ref(), &self.skills)?;
        let mut tools = self.tools;
        if !self.skills.is_empty() {
            tools.push(Arc::new(skill_tool::SkillTool::new(self.skills.clone())) as Arc<dyn Tool>);
        }
        let tools = ToolRegistry::from_shared(tools)?;
        Ok(AgentSpec {
            system_prompt,
            tools,
            skills: self.skills,
            max_output: max_tokens,
            max_iterations: self.max_iterations.or(DEFAULT_MAX_ITERATIONS),
            stall_timeout: self.stall_timeout,
            observer: self.observer,
            approver: self.approver,
            history_policy: self.history_policy,
            summarizer: self.summarizer,
            context_budget: self.context_budget,
            context_window: self.context_window,
        })
    }
}

impl Default for AgentSpecBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for AgentSpecBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSpecBuilder")
            .field("tool_count", &self.tools.len())
            .field("skills", &self.skills)
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("has_observer", &self.observer.is_some())
            .field("has_approver", &self.approver.is_some())
            .field("summarizer", &self.summarizer)
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish_non_exhaustive()
    }
}
