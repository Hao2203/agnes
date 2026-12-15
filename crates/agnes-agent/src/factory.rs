//! Building workflow subagents from a base configuration.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use agnes_message::Prompt;
use agnes_provider::Provider;

use crate::config::{AgentConfig, composed_system_prompt};
use crate::{Agent, BuildError};

/// How a subagent builds its system prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SystemOverride {
    /// Keep the base configuration's composed system prompt.
    #[default]
    Inherit,
    /// Drop the base prompt, keeping any skill catalog.
    Clear,
    /// Replace the base prompt, still composing the skill catalog.
    Set(Prompt),
}

#[derive(Debug, Clone, Copy, Default)]
enum TimeoutOverride {
    #[default]
    Inherit,
    Set(Option<Duration>),
}

impl TimeoutOverride {
    fn apply(self, target: &mut Option<Duration>) {
        if let Self::Set(timeout) = self {
            *target = timeout;
        }
    }
}

/// Per-subagent overrides.
///
/// A subagent starts from the factory's base [`AgentConfig`]. It may change
/// its provider, system prompt, timeouts, and output budget; tools, approval
/// policy, skills, and history policy always come from the base configuration.
/// Every attempt receives a fresh in-memory session from the caller.
#[derive(Clone)]
pub struct SubagentConfig {
    provider: Arc<dyn Provider>,
    system: SystemOverride,
    stall_timeout: TimeoutOverride,
    turn_timeout: TimeoutOverride,
    max_output: Option<u32>,
}

impl fmt::Debug for SubagentConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentConfig")
            .field("system", &self.system)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("max_output", &self.max_output)
            .finish_non_exhaustive()
    }
}

impl SubagentConfig {
    /// Creates overrides that inherit the base configuration except for the
    /// provider.
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            system: SystemOverride::Inherit,
            stall_timeout: TimeoutOverride::Inherit,
            turn_timeout: TimeoutOverride::Inherit,
            max_output: None,
        }
    }

    /// The provider the subagent runs against.
    #[must_use]
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// The system-prompt override.
    #[must_use]
    pub fn system(&self) -> &SystemOverride {
        &self.system
    }

    /// Uses `system` as the system-prompt override.
    #[must_use]
    pub fn with_system_override(mut self, system: SystemOverride) -> Self {
        self.system = system;
        self
    }

    /// Replaces the base system prompt for this subagent.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.system = SystemOverride::Set(prompt);
        self
    }

    /// Removes the base system prompt for this subagent.
    #[must_use]
    pub fn without_system_prompt(mut self) -> Self {
        self.system = SystemOverride::Clear;
        self
    }

    /// Overrides the stall timeout; `None` disables stall detection.
    #[must_use]
    pub fn with_stall_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.stall_timeout = TimeoutOverride::Set(timeout);
        self
    }

    /// Overrides the turn timeout; `None` removes it.
    #[must_use]
    pub fn with_turn_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.turn_timeout = TimeoutOverride::Set(timeout);
        self
    }

    /// Overrides the per-response output token budget.
    #[must_use]
    pub fn with_max_output(mut self, max_output: u32) -> Self {
        self.max_output = Some(max_output);
        self
    }

    /// Applies these overrides to `base`.
    ///
    /// Custom [`AgentFactory`] implementations use this to resolve overrides
    /// before wrapping the agent in layers. `base`'s tools, approval policy,
    /// skills, and history policy are preserved.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the overridden system prompt is too long
    /// or `max_output` is zero.
    pub fn apply(&self, base: &AgentConfig) -> Result<AgentConfig, BuildError> {
        let mut config = base.clone();
        match &self.system {
            SystemOverride::Inherit => {}
            SystemOverride::Clear => {
                config.system_prompt = composed_system_prompt(None, &config.skills)?;
            }
            SystemOverride::Set(prompt) => {
                config.system_prompt = composed_system_prompt(Some(prompt), &config.skills)?;
            }
        }
        self.stall_timeout.apply(&mut config.stall_timeout);
        self.turn_timeout.apply(&mut config.turn_timeout);
        if let Some(max_output) = self.max_output {
            config.max_output = NonZeroU32::new(max_output).ok_or(BuildError::InvalidMaxOutput)?;
        }
        Ok(config)
    }
}

/// Builds subagents with a base configuration and per-call overrides.
pub trait AgentFactory: Send + Sync {
    /// Builds an agent for one subagent call.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the overridden prompt or output budget is
    /// invalid.
    fn build(&self, config: SubagentConfig) -> Result<Agent, BuildError>;
}

/// The default [`AgentFactory`]: applies [`SubagentConfig`] overrides to a base
/// [`AgentConfig`].
#[derive(Clone)]
pub struct KernelAgentFactory {
    config: AgentConfig,
}

impl fmt::Debug for KernelAgentFactory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KernelAgentFactory")
            .field("config", &self.config)
            .finish()
    }
}

impl KernelAgentFactory {
    /// Creates a factory from a validated base configuration.
    #[must_use]
    pub fn new(config: AgentConfig) -> Self {
        Self { config }
    }

    /// The base configuration.
    #[must_use]
    pub fn config(&self) -> &AgentConfig {
        &self.config
    }
}

impl AgentFactory for KernelAgentFactory {
    fn build(&self, config: SubagentConfig) -> Result<Agent, BuildError> {
        let provider = Arc::clone(config.provider());
        let base = config.apply(&self.config)?;
        Ok(Agent::builder(provider, base).build())
    }
}
