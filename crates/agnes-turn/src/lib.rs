//! Drives a single agent turn: request a completion, run any tools the model
//! asks for, feed the results back, and repeat until the model answers.

mod clock;
mod downstream;
mod error;
mod event;
mod policy;
mod projection;
mod scan;
mod service;
mod session;
mod settings;
mod stream;
mod summarizer;
mod turn;

pub use downstream::{
    COMPACTION_KIND, COMPACTION_VERSION, CompactionCheckpoint, USAGE_KIND, UsagePayload,
};
pub use error::{StructuredOutputError, TurnError};
pub use event::AgentEvent;
pub use policy::{
    ContextError, HistoryPolicy, HistoryPolicyHandle, MaterializeOutcome, MaterializeRequest,
    PolicyCapabilities, ProjectedEntry, ProjectedSource, Projection, RawHistoryPolicy,
    RestoreRequest, SeqRange, SummaryHistoryPolicy, Trigger,
};
pub(crate) use projection::Materialized;
#[doc(hidden)]
pub use service::DynTurnService;
pub use service::{Layer, TurnCall, TurnService};
pub use session::TurnSession;
pub use settings::{DEFAULT_MAX_OUTPUT, SettingsError, TurnSettings, TurnSettingsBuilder};
pub use stream::{TurnStream, TurnStreamEvent, drain_turn, drive_turn};
pub use summarizer::{
    ProviderSummarizer, SummarizeError, SummarizeRequest, Summarizer, SummarizerHandle, Summary,
};
pub use turn::{
    BudgetLimit, DEFAULT_MAX_ITERATIONS, DEFAULT_MAX_TOOL_RESULT_BYTES, ToolCall, ToolCallRecord,
    TurnBudget, TurnEngine, TurnResult,
};

#[cfg(test)]
mod tests;
