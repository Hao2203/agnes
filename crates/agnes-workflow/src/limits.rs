use std::time::Duration;

/// Bounds on one workflow run.
///
/// The default allows four subagents at once, with no run-wide agent or token
/// budget and no cap on pipeline input. Start from [`WorkflowLimits::default`]
/// and use the `with_*` methods, or assign the public fields, to tighten it.
///
/// The type is `non_exhaustive` so new limits can be added without breaking
/// callers.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowLimits {
    /// Maximum number of agents allowed to run at the same time.
    ///
    /// Always at least one; zero is treated as one.
    pub max_concurrent_agents: usize,
    /// Maximum number of agent calls in the whole run, including failures and
    /// calls that never started.
    pub max_agents: Option<usize>,
    /// Maximum number of items accepted by one [`crate::WorkflowContext::pipeline`]
    /// call.
    pub max_pipeline_items: Option<usize>,
    /// Maximum total tokens, input plus output, before new calls are rejected.
    ///
    /// Checked when a call is admitted and again once it acquires a
    /// concurrency slot, using usage from completed calls. A call that is
    /// already talking to the provider can still push the total past the
    /// limit. Failed calls may still report usage consumed before the failure,
    /// and cancelled calls include earlier retried attempts, so the accounted
    /// total is a lower bound on backend usage.
    pub max_total_tokens: Option<u64>,
    /// Maximum attempts for one agent call, including the first.
    ///
    /// Only retryable failures are retried, and only while the attempt has
    /// not started any tool: retryable provider or turn errors (transport
    /// failures, retryable HTTP statuses, and stalls) and the outer
    /// [`Self::agent_timeout`]. An engine `turn_timeout` is not retried. A
    /// value of zero is treated as one.
    ///
    /// A retry reruns the whole turn from a fresh history. Once a tool starts,
    /// the attempt is not retried, because rerunning the turn could repeat the
    /// tool's side effects. The call keeps its concurrency slot during the
    /// backoff.
    pub max_attempts: u32,
    /// Base delay for exponential retry backoff.
    ///
    /// Attempt `n` waits `retry_base_delay * 2^(n-1)`, capped at five seconds,
    /// reduced by up to 20% of jitter that varies per call.
    pub retry_base_delay: Duration,
    /// Maximum wall-clock time for one attempt, if any.
    ///
    /// This is the workflow's sole wall-clock guard for a stuck attempt. A
    /// timed-out attempt is dropped with [`crate::AgentCallError::Timeout`], which is
    /// retryable. It is independent of the turn engine's active-time
    /// `turn_timeout`: that timer is not injected into the subagent's
    /// [`RequestContext`](agnes_agent::RequestContext) as a deadline, and when
    /// it fires the resulting [`crate::TurnError::DeadlineExceeded`] is
    /// [`crate::AgentCallError::Turn`] for text calls and nested under
    /// [`crate::AgentCallError::Agent`] for structured calls; it is not
    /// retryable.
    ///
    /// This bounds a stuck turn; it is not a progress-based stall detector.
    /// Zero is not special-cased: every attempt then times out immediately.
    pub agent_timeout: Option<Duration>,
    /// Maximum gap between streamed provider events within one response.
    ///
    /// Unlike [`Self::agent_timeout`], the timer restarts on every event the
    /// backend reports, so a response that keeps producing text or keep-alives
    /// may run longer than this. A gap longer than the timeout aborts the
    /// attempt with a stall error, which is retryable. Providers that do not
    /// stream report progress only when the whole response is ready, so the
    /// timeout then bounds each round trip.
    pub stall_timeout: Option<Duration>,
}

impl WorkflowLimits {
    /// Sets the maximum number of agents running at once.
    #[must_use]
    pub fn with_max_concurrent_agents(mut self, max_concurrent_agents: usize) -> Self {
        self.max_concurrent_agents = max_concurrent_agents;
        self
    }

    /// Sets the maximum number of agent calls in the whole run.
    #[must_use]
    pub fn with_max_agents(mut self, max_agents: usize) -> Self {
        self.max_agents = Some(max_agents);
        self
    }

    /// Sets the maximum number of items accepted by one pipeline.
    #[must_use]
    pub fn with_max_pipeline_items(mut self, max_pipeline_items: usize) -> Self {
        self.max_pipeline_items = Some(max_pipeline_items);
        self
    }

    /// Sets the total token budget for the run.
    #[must_use]
    pub fn with_max_total_tokens(mut self, max_total_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_total_tokens);
        self
    }

    /// Sets the maximum attempts per agent call.
    #[must_use]
    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Sets the base delay for retry backoff.
    #[must_use]
    pub fn with_retry_base_delay(mut self, retry_base_delay: Duration) -> Self {
        self.retry_base_delay = retry_base_delay;
        self
    }

    /// Sets the per-attempt wall-clock timeout.
    #[must_use]
    pub fn with_agent_timeout(mut self, agent_timeout: Duration) -> Self {
        self.agent_timeout = Some(agent_timeout);
        self
    }

    /// Sets the maximum gap between streamed provider events.
    #[must_use]
    pub fn with_stall_timeout(mut self, stall_timeout: Duration) -> Self {
        self.stall_timeout = Some(stall_timeout);
        self
    }
}

impl Default for WorkflowLimits {
    fn default() -> Self {
        Self {
            max_concurrent_agents: 4,
            max_agents: None,
            max_pipeline_items: None,
            max_total_tokens: None,
            max_attempts: 3,
            retry_base_delay: Duration::from_millis(200),
            agent_timeout: None,
            stall_timeout: None,
        }
    }
}
