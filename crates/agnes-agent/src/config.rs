//! Reusable, provider-independent agent configuration.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use agnes_message::{Prompt, PromptError};
use agnes_skill::SkillSet;
use agnes_tool::{ApprovalPolicy, RegistryError, Tool, ToolRegistry};
use agnes_turn::{
    DEFAULT_MAX_ITERATIONS, DEFAULT_MAX_TOOL_RESULT_BYTES, HistoryPolicyHandle, RawHistoryPolicy,
    SummarizerHandle, TurnBudget,
};

use crate::skill_tool;

/// Token budget used when [`AgentConfigBuilder::max_output`] is not called.
pub const DEFAULT_MAX_OUTPUT: u32 = 1_024;

/// Provider-independent configuration of an agent.
///
/// The configuration owns tools, skills, prompt settings, history policy, and
/// limits. It does not own a provider or a session: the host supplies the
/// provider to [`crate::Agent::builder`] and a [`TurnSession`] to each call.
///
/// [`TurnSession`]: agnes_turn::TurnSession
#[derive(Clone)]
pub struct AgentConfig {
    pub(crate) system_prompt: Option<Prompt>,
    pub(crate) tools: ToolRegistry,
    pub(crate) skills: SkillSet,
    pub(crate) max_output: NonZeroU32,
    pub(crate) max_iterations: Option<usize>,
    pub(crate) stall_timeout: Option<Duration>,
    pub(crate) turn_timeout: Option<Duration>,
    pub(crate) tool_timeout: Option<Duration>,
    pub(crate) max_tool_result_bytes: usize,
    pub(crate) turn_budget: TurnBudget,
    pub(crate) history_policy: HistoryPolicyHandle,
    pub(crate) summarizer: Option<SummarizerHandle>,
    pub(crate) context_budget: Option<u64>,
    pub(crate) context_window: Option<u64>,
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentConfig")
            .field("system_prompt", &self.system_prompt)
            .field("tools", &self.tools)
            .field("skills", &self.skills)
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("turn_budget", &self.turn_budget)
            .field("history_policy", &self.history_policy)
            .field("summarizer", &self.summarizer)
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish()
    }
}

impl AgentConfig {
    /// Creates a builder with no tools, no skills, and the default output
    /// budget.
    #[must_use]
    pub fn builder() -> AgentConfigBuilder {
        AgentConfigBuilder::new()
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
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.stall_timeout
    }

    /// The active-time limit for one turn, if one is enforced.
    #[must_use]
    pub fn turn_timeout(&self) -> Option<Duration> {
        self.turn_timeout
    }

    /// The active-time limit for one tool execution, if one is enforced.
    #[must_use]
    pub fn tool_timeout(&self) -> Option<Duration> {
        self.tool_timeout
    }

    /// The byte cap for one tool result.
    #[must_use]
    pub fn max_tool_result_bytes(&self) -> usize {
        self.max_tool_result_bytes
    }

    /// The token and tool-call limits for one turn.
    #[must_use]
    pub fn turn_budget(&self) -> TurnBudget {
        self.turn_budget
    }

    /// The context policy the service applies to every session.
    #[must_use]
    pub fn history_policy(&self) -> &HistoryPolicyHandle {
        &self.history_policy
    }

    /// The summarizer context policies may use, if any.
    #[must_use]
    pub fn summarizer(&self) -> Option<&SummarizerHandle> {
        self.summarizer.as_ref()
    }

    /// The explicit input-token budget for one request context, if any.
    #[must_use]
    pub fn context_budget(&self) -> Option<u64> {
        self.context_budget
    }

    /// The provider's total context window, if known.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }
}

pub(crate) fn composed_system_prompt(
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

/// Builds an [`AgentConfig`] without constructing a provider or a service.
pub struct AgentConfigBuilder {
    system_prompt: Option<Prompt>,
    tools: Vec<Arc<dyn Tool>>,
    skills: SkillSet,
    max_output: u32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    turn_timeout: Option<Duration>,
    tool_timeout: Option<Duration>,
    max_tool_result_bytes: usize,
    turn_budget: TurnBudget,
    approval_policy: Option<Arc<dyn ApprovalPolicy>>,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl AgentConfigBuilder {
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
            turn_timeout: None,
            tool_timeout: None,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            turn_budget: TurnBudget::default(),
            approval_policy: None,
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
    ///
    /// A non-empty set adds a catalog to the system prompt and registers a
    /// `Skill` tool.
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

    /// Sets the approval policy for every tool call.
    ///
    /// Without a policy the registry uses
    /// [`DenyWrites`](agnes_tool::DenyWrites), which allows read-only tools and
    /// denies the rest.
    #[must_use]
    pub fn with_approval_policy(mut self, policy: Arc<dyn ApprovalPolicy>) -> Self {
        self.approval_policy = Some(policy);
        self
    }

    /// Sets the active-time limit for one turn.
    #[must_use]
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = Some(timeout);
        self
    }

    /// Sets the active-time limit for one tool execution.
    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = Some(timeout);
        self
    }

    /// Sets the byte cap for one tool result.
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

    /// Sets the context policy the service applies to every session.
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

    /// Validates the configuration and builds it.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the output budget is zero, a tool name is
    /// invalid or duplicated, or the composed system prompt is too long.
    pub fn build(self) -> Result<AgentConfig, BuildError> {
        let max_tokens = NonZeroU32::new(self.max_output).ok_or(BuildError::InvalidMaxOutput)?;
        let system_prompt = composed_system_prompt(self.system_prompt.as_ref(), &self.skills)?;
        let mut tools = self.tools;
        if !self.skills.is_empty() {
            tools.push(Arc::new(skill_tool::SkillTool::new(self.skills.clone())) as Arc<dyn Tool>);
        }
        let tools = match self.approval_policy {
            Some(policy) => ToolRegistry::from_shared_with_policy(tools, policy)?,
            None => ToolRegistry::from_shared(tools)?,
        };
        Ok(AgentConfig {
            system_prompt,
            tools,
            skills: self.skills,
            max_output: max_tokens,
            max_iterations: self.max_iterations.or(DEFAULT_MAX_ITERATIONS),
            stall_timeout: self.stall_timeout,
            turn_timeout: self.turn_timeout,
            tool_timeout: self.tool_timeout,
            max_tool_result_bytes: self.max_tool_result_bytes,
            turn_budget: self.turn_budget,
            history_policy: self.history_policy,
            summarizer: self.summarizer,
            context_budget: self.context_budget,
            context_window: self.context_window,
        })
    }
}

impl Default for AgentConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for AgentConfigBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentConfigBuilder")
            .field("tool_count", &self.tools.len())
            .field("skills", &self.skills)
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("turn_budget", &self.turn_budget)
            .field("has_approval_policy", &self.approval_policy.is_some())
            .field("history_policy", &self.history_policy)
            .field("summarizer", &self.summarizer)
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish_non_exhaustive()
    }
}

/// Failures returned when validating an agent configuration.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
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
