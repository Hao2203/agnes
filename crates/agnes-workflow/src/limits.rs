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
    /// limit. Failed or cancelled calls report no usage, so the accounted
    /// total is a lower bound on backend usage.
    pub max_total_tokens: Option<u64>,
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
}

impl Default for WorkflowLimits {
    fn default() -> Self {
        Self {
            max_concurrent_agents: 4,
            max_agents: None,
            max_pipeline_items: None,
            max_total_tokens: None,
        }
    }
}
