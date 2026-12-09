/// Bounds on one workflow run.
///
/// The defaults allow four subagents at once, with no run-wide agent or token
/// budget and no cap on pipeline input. Set [`WorkflowLimits::max_agents`],
/// [`WorkflowLimits::max_pipeline_items`], and [`WorkflowLimits::max_total_tokens`]
/// when a workflow fans out over untrusted input.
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
    /// Checked when a call starts, using usage from completed calls; a call
    /// already in flight can push the total past the limit. Failed calls
    /// report no usage, so the accounted total is a lower bound on backend
    /// usage.
    pub max_total_tokens: Option<u64>,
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
