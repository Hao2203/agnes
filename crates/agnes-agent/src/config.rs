//! Reusable, provider-independent agent configuration.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use agnes_message::{Prompt, PromptError};
use agnes_skill::SkillSet;
use agnes_tool::{ApprovalPolicy, RegistryError, Tool, ToolRegistry};
use agnes_turn::{
    HistoryPolicyHandle, SettingsError, SummarizerHandle, TurnBudget, TurnSettings,
    TurnSettingsBuilder,
};

use crate::skill_tool;

/// Provider-independent configuration of an agent.
///
/// The configuration owns tools, skills, prompt settings, and a validated
/// [`TurnSettings`] value. It does not own a provider or a session: the host
/// supplies the provider to [`crate::Agent::builder`] and a [`TurnSession`] to
/// each call.
///
/// [`TurnSession`]: agnes_turn::TurnSession
#[derive(Clone)]
pub struct AgentConfig {
    pub(crate) system_prompt: Option<Prompt>,
    pub(crate) tools: ToolRegistry,
    pub(crate) skills: SkillSet,
    pub(crate) turn: TurnSettings,
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentConfig")
            .field("system_prompt", &self.system_prompt)
            .field("tools", &self.tools)
            .field("skills", &self.skills)
            .field("turn", &self.turn)
            .finish()
    }
}

impl AgentConfig {
    /// Creates a builder with no tools, no skills, and the default runtime
    /// settings.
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

    /// The validated runtime settings consumed by the turn engine.
    #[must_use]
    pub fn settings(&self) -> &TurnSettings {
        &self.turn
    }

    /// The per-response output token budget.
    #[must_use]
    pub fn max_output(&self) -> u32 {
        self.turn.max_output()
    }

    /// The round-trip cap for one turn, or `None` when uncapped.
    #[must_use]
    pub fn max_iterations(&self) -> Option<usize> {
        self.turn.max_iterations()
    }

    /// The maximum gap between streamed provider events, if one is enforced.
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.turn.stall_timeout()
    }

    /// The active-time limit for one turn, if one is enforced.
    ///
    /// Consumer pauses do not count against this limit. It is independent of
    /// any host-level wall-clock timeout.
    #[must_use]
    pub fn turn_timeout(&self) -> Option<Duration> {
        self.turn.turn_timeout()
    }

    /// The active-time limit for one tool execution, if one is enforced.
    #[must_use]
    pub fn tool_timeout(&self) -> Option<Duration> {
        self.turn.tool_timeout()
    }

    /// The byte cap for one tool result.
    #[must_use]
    pub fn max_tool_result_bytes(&self) -> usize {
        self.turn.max_tool_result_bytes()
    }

    /// The token and tool-call limits for one turn.
    #[must_use]
    pub fn turn_budget(&self) -> TurnBudget {
        self.turn.turn_budget()
    }

    /// The context policy the service applies to every session.
    #[must_use]
    pub fn history_policy(&self) -> &HistoryPolicyHandle {
        self.turn.history_policy()
    }

    /// The summarizer context policies may use, if any.
    #[must_use]
    pub fn summarizer(&self) -> Option<&SummarizerHandle> {
        self.turn.summarizer()
    }

    /// The explicit input-token budget for one request context, if any.
    #[must_use]
    pub fn context_budget(&self) -> Option<u64> {
        self.turn.context_budget()
    }

    /// The provider's total context window, if known.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        self.turn.context_window()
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
///
/// Runtime knobs are delegated to [`TurnSettingsBuilder`], so their names and
/// defaults stay in one place.
pub struct AgentConfigBuilder {
    system_prompt: Option<Prompt>,
    tools: Vec<Arc<dyn Tool>>,
    skills: SkillSet,
    approval_policy: Option<Arc<dyn ApprovalPolicy>>,
    turn: TurnSettingsBuilder,
}

impl AgentConfigBuilder {
    /// Creates a builder with no tools, no skills, and the default runtime
    /// settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            system_prompt: None,
            tools: Vec::new(),
            skills: SkillSet::default(),
            approval_policy: None,
            turn: TurnSettingsBuilder::new(),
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
        self.turn = self.turn.max_output(max_output);
        self
    }

    /// Sets the round-trip cap for one turn.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.turn = self.turn.with_max_iterations(max_iterations);
        self
    }

    /// Sets the maximum gap between streamed provider events.
    #[must_use]
    pub fn with_stall_timeout(mut self, stall_timeout: Duration) -> Self {
        self.turn = self.turn.with_stall_timeout(stall_timeout);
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
    ///
    /// Consumer pauses do not count against this limit.
    #[must_use]
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn = self.turn.with_turn_timeout(timeout);
        self
    }

    /// Sets the active-time limit for one tool execution.
    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.turn = self.turn.with_tool_timeout(timeout);
        self
    }

    /// Sets the byte cap for one tool result.
    #[must_use]
    pub fn with_max_tool_result_bytes(mut self, limit: usize) -> Self {
        self.turn = self.turn.with_max_tool_result_bytes(limit);
        self
    }

    /// Sets the token and tool-call limits for one turn.
    #[must_use]
    pub fn with_turn_budget(mut self, budget: TurnBudget) -> Self {
        self.turn = self.turn.with_turn_budget(budget);
        self
    }

    /// Sets the context policy the service applies to every session.
    #[must_use]
    pub fn with_history_policy(mut self, policy: HistoryPolicyHandle) -> Self {
        self.turn = self.turn.with_history_policy(policy);
        self
    }

    /// Sets the summarizer context policies may use.
    #[must_use]
    pub fn with_summarizer(mut self, summarizer: SummarizerHandle) -> Self {
        self.turn = self.turn.with_summarizer(summarizer);
        self
    }

    /// Sets the explicit input-token budget for one request context.
    #[must_use]
    pub fn with_context_budget(mut self, budget: u64) -> Self {
        self.turn = self.turn.with_context_budget(budget);
        self
    }

    /// Sets the provider's total context window in tokens.
    #[must_use]
    pub fn with_context_window(mut self, window: u64) -> Self {
        self.turn = self.turn.with_context_window(window);
        self
    }

    /// Validates the configuration and builds it.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the output budget is zero, a tool name is
    /// invalid or duplicated, or the composed system prompt is too long.
    pub fn build(self) -> Result<AgentConfig, BuildError> {
        let turn = self.turn.build()?;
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
            turn,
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
            .field("has_approval_policy", &self.approval_policy.is_some())
            .field("turn", &self.turn)
            .finish_non_exhaustive()
    }
}

/// Failures returned when validating an agent configuration.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The output token budget must be positive.
    #[error("The max_output value must be greater than zero.")]
    InvalidMaxOutput,
    /// A tool name was invalid or duplicated.
    #[error(transparent)]
    Tools(#[from] RegistryError),
    /// The composed system prompt exceeded [`Prompt::MAX_LEN`].
    #[error(transparent)]
    SystemPrompt(#[from] PromptError),
    /// Turn settings failed validation.
    #[error(transparent)]
    Settings(SettingsError),
}

impl From<SettingsError> for BuildError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::InvalidMaxOutput => Self::InvalidMaxOutput,
            other => Self::Settings(other),
        }
    }
}
