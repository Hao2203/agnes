//! Orchestrates many isolated subagents from Rust code.
//!
//! A [`WorkflowContext`] pairs a provider (or a provider factory) with an
//! [`AgentSpec`] and runs each [`WorkflowContext::agent`] call against a fresh
//! history. Fan-out goes
//! through [`WorkflowContext::pipeline`], which preserves input order while
//! running a bounded number of calls at once.
//!
//! ```
//! # use std::sync::Arc;
//! # use agnes_agent::{AgentSpec, Prompt};
//! # use agnes_provider::MockProvider;
//! # use agnes_workflow::{AgentOpts, WorkflowContext, WorkflowLimits};
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let context = WorkflowContext::new(
//!     Arc::new(MockProvider::new()),
//!     AgentSpec::builder().build()?,
//!     WorkflowLimits::default(),
//! );
//!
//! let results = context
//!     .pipeline(["a", "b"], 2, |context, value| async move {
//!         context
//!             .agent(Prompt::try_from(value)?, AgentOpts::new())
//!             .await
//!     })
//!     .await?;
//!
//! assert_eq!(results.len(), 2);
//! # Ok(())
//! # }
//! ```
//!
//! Every call gets its own history, so subagents cannot see each other's
//! messages. Usage is aggregated in [`WorkflowContext::stats`], and calls can
//! be observed through [`WorkflowContext::subscribe`] or stopped through
//! [`WorkflowContext::cancel`]. Transient provider failures are retried with
//! exponential backoff, [`WorkflowLimits::agent_timeout`] bounds each attempt,
//! and [`WorkflowLimits::stall_timeout`] aborts an attempt whose provider
//! stream stops reporting progress. A retry restarts the turn from a fresh
//! history, so tools it already called may run again.

mod context;
mod error;
mod event;
mod limits;
mod run_log;
mod runner;
mod workflow;

pub use agnes_agent::{
    AgentError, AgentRun, AgentSpec, BuildError, Prompt, PromptError, StructuredAgentRun,
    TurnError, TurnResult,
};
pub use agnes_provider::{ModelId, Provider, ProviderFactory, Usage};
pub use context::{AgentOpts, RunStats, WorkflowContext};
pub use error::{AgentCallError, NameProblem, WorkflowError};
pub use event::{AgentStatus, WorkflowEvent};
pub use limits::WorkflowLimits;
pub use run_log::{RunLog, RunMetadata, RunStatus};
pub use runner::{AgentSpecRunner, SubagentOutput, SubagentRequest, SubagentRunner};
pub use workflow::{ErasedWorkflow, Workflow, WorkflowMeta, WorkflowRegistry};
