//! Validated runtime settings consumed directly by [`TurnEngine`](crate::TurnEngine).

use std::fmt;
use std::num::NonZeroU32;
use std::time::Duration;

use thiserror::Error;

use crate::{
    DEFAULT_MAX_ITERATIONS, DEFAULT_MAX_TOOL_RESULT_BYTES, HistoryPolicyHandle, RawHistoryPolicy,
    SummarizerHandle, TurnBudget,
};

/// Token budget used when [`TurnSettingsBuilder::max_output`] is not called.
pub const DEFAULT_MAX_OUTPUT: u32 = 1_024;

/// A tested set of runtime knobs for one turn service.
#[derive(Clone)]
pub struct TurnSettings {
    max_output: NonZeroU32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    turn_timeout: Option<Duration>,
    tool_timeout: Option<Duration>,
    max_tool_result_bytes: usize,
    turn_budget: TurnBudget,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl fmt::Debug for TurnSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnSettings")
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("turn_budget", &self.turn_budget)
            .field("history_policy", &self.history_policy)
            .field("has_summarizer", &self.summarizer.is_some())
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish()
    }
}

impl Default for TurnSettings {
    fn default() -> Self {
        Self::builder()
            .build()
            .expect("default turn settings are valid")
    }
}

impl TurnSettings {
    /// Starts building validated runtime settings.
    #[must_use]
    pub fn builder() -> TurnSettingsBuilder {
        TurnSettingsBuilder::new()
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
    ///
    /// Consumer pauses do not count against this limit. It is independent of
    /// any host-level wall-clock timeout.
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

    /// Replaces the per-response output budget after validating it.
    ///
    /// # Errors
    ///
    /// Returns [`SettingsError::InvalidMaxOutput`] when `max_output` is zero.
    pub fn with_max_output(mut self, max_output: u32) -> Result<Self, SettingsError> {
        self.max_output = NonZeroU32::new(max_output).ok_or(SettingsError::InvalidMaxOutput)?;
        Ok(self)
    }

    /// Replaces the active-time limit for one turn; `None` removes it.
    #[must_use]
    pub fn with_turn_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.turn_timeout = timeout;
        self
    }

    /// Replaces the maximum gap between streamed provider events.
    #[must_use]
    pub fn with_stall_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.stall_timeout = timeout;
        self
    }
}

/// Builds [`TurnSettings`] without constructing a provider or a service.
#[derive(Clone)]
pub struct TurnSettingsBuilder {
    max_output: u32,
    max_iterations: Option<usize>,
    stall_timeout: Option<Duration>,
    turn_timeout: Option<Duration>,
    tool_timeout: Option<Duration>,
    max_tool_result_bytes: usize,
    turn_budget: TurnBudget,
    history_policy: HistoryPolicyHandle,
    summarizer: Option<SummarizerHandle>,
    context_budget: Option<u64>,
    context_window: Option<u64>,
}

impl TurnSettingsBuilder {
    /// Creates a builder with the default runtime settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_output: DEFAULT_MAX_OUTPUT,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            stall_timeout: None,
            turn_timeout: None,
            tool_timeout: None,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            turn_budget: TurnBudget::default(),
            history_policy: HistoryPolicyHandle::new(RawHistoryPolicy),
            summarizer: None,
            context_budget: None,
            context_window: None,
        }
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

    /// Sets the active-time limit for one turn.
    ///
    /// Consumer pauses do not count against this limit.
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

    /// Validates the settings and builds them.
    ///
    /// # Errors
    ///
    /// Returns [`SettingsError::InvalidMaxOutput`] when `max_output` is zero.
    pub fn build(self) -> Result<TurnSettings, SettingsError> {
        let max_output = NonZeroU32::new(self.max_output).ok_or(SettingsError::InvalidMaxOutput)?;
        Ok(TurnSettings {
            max_output,
            max_iterations: self.max_iterations,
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

impl Default for TurnSettingsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TurnSettingsBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnSettingsBuilder")
            .field("max_output", &self.max_output)
            .field("max_iterations", &self.max_iterations)
            .field("stall_timeout", &self.stall_timeout)
            .field("turn_timeout", &self.turn_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("turn_budget", &self.turn_budget)
            .field("history_policy", &self.history_policy)
            .field("has_summarizer", &self.summarizer.is_some())
            .field("context_budget", &self.context_budget)
            .field("context_window", &self.context_window)
            .finish()
    }
}

/// Failures returned when validating runtime settings.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SettingsError {
    /// The output token budget must be positive.
    #[error("The max_output value must be greater than zero.")]
    InvalidMaxOutput,
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_MAX_ITERATIONS, DEFAULT_MAX_OUTPUT, DEFAULT_MAX_TOOL_RESULT_BYTES, SettingsError,
        TurnSettings,
    };

    #[test]
    fn default_settings_match_the_public_defaults() {
        let settings = TurnSettings::default();
        assert_eq!(settings.max_output(), DEFAULT_MAX_OUTPUT);
        assert_eq!(settings.max_iterations(), DEFAULT_MAX_ITERATIONS);
        assert_eq!(
            settings.max_tool_result_bytes(),
            DEFAULT_MAX_TOOL_RESULT_BYTES
        );
        assert_eq!(settings.stall_timeout(), None);
        assert_eq!(settings.turn_timeout(), None);
        assert_eq!(settings.tool_timeout(), None);
        assert_eq!(settings.context_budget(), None);
        assert_eq!(settings.context_window(), None);
        assert!(settings.summarizer().is_none());
    }

    #[test]
    fn builder_rejects_a_zero_output_budget() {
        assert!(matches!(
            TurnSettings::builder().max_output(0).build(),
            Err(SettingsError::InvalidMaxOutput)
        ));
    }

    #[test]
    fn override_setters_revalidate_and_replace_values() {
        let settings = TurnSettings::default();
        assert!(matches!(
            settings.clone().with_max_output(0),
            Err(SettingsError::InvalidMaxOutput)
        ));
        let updated = settings
            .with_max_output(7)
            .unwrap()
            .with_turn_timeout(Some(std::time::Duration::from_millis(5)))
            .with_stall_timeout(None);
        assert_eq!(updated.max_output(), 7);
        assert_eq!(
            updated.turn_timeout(),
            Some(std::time::Duration::from_millis(5))
        );
        assert_eq!(updated.stall_timeout(), None);
    }
}
