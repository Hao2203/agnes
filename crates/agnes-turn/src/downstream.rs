//! Payloads and kind names for downstream events written by the kernel or a
//! context policy.
//!
//! The kernel persists these facts but does not interpret them; hosts and
//! policies agree on the payload through these types.

use agnes_history::Seq;
use agnes_message::{Message, Text};
use agnes_provider::Usage;
use serde::{Deserialize, Serialize};

use crate::policy::SeqRange;

/// Kind of the per-response token usage fact.
pub const USAGE_KIND: &str = "kernel.usage@v1";
/// Kind of a compaction checkpoint.
pub const COMPACTION_KIND: &str = "kernel.compaction@v1";
/// Version carried in [`CompactionCheckpoint::version`].
pub const COMPACTION_VERSION: u32 = 1;

/// Payload of a [`USAGE_KIND`] event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsagePayload {
    /// Tokens sent to the model.
    pub input_tokens: u32,
    /// Tokens produced by the model.
    pub output_tokens: u32,
    /// Model that produced the response.
    pub model: Text,
}

/// Payload of a [`COMPACTION_KIND`] event.
///
/// This is the standard envelope described by the design docs: superseded
/// ranges, the replacement messages, the covered sequence, the model, the
/// policy identity, usage, trigger, and an idempotency key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionCheckpoint {
    /// Envelope version; present policies write [`COMPACTION_VERSION`].
    pub version: u32,
    /// Policy identity, such as `summary@v1`.
    pub policy: Text,
    /// Event ranges replaced by this checkpoint.
    pub superseded: Vec<SeqRange>,
    /// Last sequence covered by the summary.
    pub summarized_through: Seq,
    /// Replacement messages; the envelope allows any number, while
    /// `summary@v1` writes one summary message.
    pub messages: Vec<Message>,
    /// Model that produced the summary.
    pub model: Text,
    /// Usage spent on the summary.
    pub usage: Usage,
    /// Why compaction ran: `turn_start`, `budget_pressure`,
    /// `before_request`, or `overflow`.
    pub trigger: Text,
    /// Stable key hosts may use to cache the summary.
    pub idempotency_key: Text,
}
