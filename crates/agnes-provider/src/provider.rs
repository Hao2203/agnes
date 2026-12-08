use agnes_message::{ContentBlock, Message, Text, ToolSpec};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{ModelId, ProviderError};

/// A single request to a provider.
///
/// All slices borrow from the caller, so sending a turn does not clone the
/// conversation history.
#[derive(Debug, Clone, Copy)]
pub struct CompletionRequest<'a> {
    /// Optional system prompt.
    pub system: Option<&'a str>,
    /// Conversation history, oldest message first.
    pub messages: &'a [Message],
    /// Tools the model may call.
    pub tools: &'a [ToolSpec],
    /// Upper bound on generated tokens.
    pub max_tokens: u32,
    /// When set, the model must produce text matching this JSON Schema.
    pub output_schema: Option<&'a serde_json::Value>,
}

/// Why the model stopped generating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The model finished its answer.
    EndTurn,
    /// The token budget was exhausted.
    MaxTokens,
    /// The model wants to call one or more tools.
    ToolUse,
    /// A configured stop sequence was produced.
    StopSequence,
    /// The model declined the request.
    Refusal,
    /// Any other provider-specific reason.
    Other(Text),
}

impl StopReason {
    /// Maps a provider-reported stop reason string.
    #[must_use]
    pub fn from_wire(value: &str) -> Self {
        match value {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "tool_use" => Self::ToolUse,
            "stop_sequence" => Self::StopSequence,
            "refusal" => Self::Refusal,
            other => Self::Other(Text::from(other)),
        }
    }
}

/// Token accounting for one request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Tokens sent to the model.
    pub input_tokens: u32,
    /// Tokens produced by the model.
    pub output_tokens: u32,
}

/// What a provider returned for one [`CompletionRequest`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionResponse {
    /// Ordered content blocks produced by the model.
    pub content: Vec<ContentBlock>,
    /// Why generation stopped.
    pub stop_reason: StopReason,
    /// Token accounting reported by the provider.
    pub usage: Usage,
}

/// The kind of backend behind a [`Provider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// The offline deterministic provider.
    Mock,
    /// The Anthropic Messages API.
    Anthropic,
}

/// A conversational model backend.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Requests one model completion.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when the backend cannot produce a response.
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError>;

    /// The model this provider is configured for.
    fn model(&self) -> &ModelId;

    /// The backend kind, useful for logging.
    fn kind(&self) -> ProviderKind;
}
