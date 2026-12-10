use std::pin::Pin;

use agnes_message::{ContentBlock, Context, Text, ToolSpec};
use async_trait::async_trait;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};

use crate::{ModelId, ProviderError};

/// One block of the system prompt.
///
/// Providers that support prompt caching may cache up to a block marked
/// [`SystemBlock::cached`]; others treat every block as plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemBlock<'a> {
    /// The text of the block.
    pub text: &'a str,
    /// Whether the provider should cache this prefix when it can.
    pub cache: bool,
}

impl<'a> SystemBlock<'a> {
    /// Creates an uncached block.
    #[must_use]
    pub const fn new(text: &'a str) -> Self {
        Self { text, cache: false }
    }

    /// Creates a block the provider may cache.
    #[must_use]
    pub const fn cached(text: &'a str) -> Self {
        Self { text, cache: true }
    }
}

/// A single request to a provider.
///
/// All slices borrow from the caller, so sending a turn does not clone the
/// conversation history.
#[derive(Debug, Clone, Copy)]
pub struct CompletionRequest<'a> {
    /// Per-call model override; `None` uses the provider's configured model.
    pub model: Option<&'a ModelId>,
    /// Ordered system blocks; an empty slice means no system prompt.
    pub system: &'a [SystemBlock<'a>],
    /// Conversation context, oldest message first.
    pub messages: Context<'a>,
    /// Tools the model may call.
    pub tools: &'a [ToolSpec],
    /// Upper bound on generated tokens.
    pub max_tokens: u32,
    /// When set, the model must produce text matching this JSON Schema.
    pub output_schema: Option<&'a serde_json::Value>,
}

/// What a backend supports beyond the base [`Provider`] contract.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each capability is independently meaningful to callers"
)]
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    /// Emits incremental text deltas while generating.
    pub streaming: bool,
    /// Honours [`SystemBlock::cache`] as a prompt-cache breakpoint.
    pub prompt_caching: bool,
    /// Accepts more than one system block.
    pub system_blocks: bool,
    /// Accepts a JSON Schema for the final response.
    pub structured_output: bool,
}

/// Why the model stopped generating.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

impl Usage {
    /// Adds two usage records, saturating at the integer limits.
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
        }
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        *self = (*self).saturating_add(other);
    }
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

/// One event from a streaming completion.
///
/// On success a stream yields exactly one [`StreamEvent::Finished`] as its
/// last item. Every other event means the backend is still making progress;
/// consumers that watch for stalls should treat all variants alike. A stream
/// may instead end with an error item when the backend fails mid-response.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// The backend made progress without completing any assistant text, such
    /// as a keep-alive or a fragment of tool arguments.
    Progress,
    /// A fragment of assistant text.
    ///
    /// The fragments concatenate to the text blocks of the final response, in
    /// order.
    Delta(Text),
    /// The completed response. This is always the last event.
    Finished(CompletionResponse),
}

/// A boxed stream of [`StreamEvent`]s.
///
/// The lifetime is tied to the borrow passed to
/// [`Provider::complete_stream`].
pub type CompletionStream<'a> =
    Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send + 'a>>;

/// The kind of backend behind a [`Provider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderKind {
    /// The offline deterministic provider.
    Mock,
    /// The Anthropic Messages API.
    Anthropic,
    /// An OpenAI-compatible Chat Completions API.
    OpenAi,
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

    /// Requests one model completion as a stream of events.
    ///
    /// The default implementation calls [`Provider::complete`] and wraps the
    /// whole response in a single [`StreamEvent::Finished`], so backends that
    /// do not support streaming still work. Override it to report progress
    /// while the model generates.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when the backend cannot start the response.
    /// Failures after that point arrive as items in the returned stream.
    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        Ok(Box::pin(stream::once(async move {
            self.complete(request).await.map(StreamEvent::Finished)
        })))
    }

    /// The model this provider is configured for.
    fn model(&self) -> &ModelId;

    /// The backend kind, useful for logging.
    fn kind(&self) -> ProviderKind;

    /// What this backend supports beyond the base contract.
    ///
    /// The default declares no optional features.
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }
}

#[async_trait]
impl<P> Provider for Box<P>
where
    P: Provider + ?Sized,
{
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        (**self).complete(request).await
    }

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        (**self).complete_stream(request).await
    }

    fn model(&self) -> &ModelId {
        (**self).model()
    }

    fn kind(&self) -> ProviderKind {
        (**self).kind()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        (**self).capabilities()
    }
}

#[async_trait]
impl<P> Provider for std::sync::Arc<P>
where
    P: Provider + ?Sized,
{
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        (**self).complete(request).await
    }

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        (**self).complete_stream(request).await
    }

    fn model(&self) -> &ModelId {
        (**self).model()
    }

    fn kind(&self) -> ProviderKind {
        (**self).kind()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        (**self).capabilities()
    }
}

/// Creates provider handles for individual calls.
///
/// A workflow uses a factory when different calls may target different
/// models. An `Arc<P>` where `P: Provider` is itself a factory that always
/// returns the same provider and ignores the requested model; backends that
/// can be rebuilt for another model implement this trait directly.
pub trait ProviderFactory: Send + Sync {
    /// Returns a provider for `model`, or the factory's default when `None`.
    fn for_model(&self, model: Option<&ModelId>) -> std::sync::Arc<dyn Provider>;
}

impl<P> ProviderFactory for std::sync::Arc<P>
where
    P: Provider + 'static,
{
    fn for_model(&self, _model: Option<&ModelId>) -> std::sync::Arc<dyn Provider> {
        <std::sync::Arc<P> as Clone>::clone(self) as std::sync::Arc<dyn Provider>
    }
}

impl ProviderFactory for std::sync::Arc<dyn Provider> {
    fn for_model(&self, _model: Option<&ModelId>) -> std::sync::Arc<dyn Provider> {
        std::sync::Arc::clone(self)
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::Context;

    use crate::{CompletionRequest, MockProvider, Provider, ProviderKind, StreamEvent, Usage};

    #[tokio::test]
    async fn a_boxed_provider_forwards_calls() {
        let provider: Box<dyn Provider> = Box::new(MockProvider::new());
        assert_eq!(provider.kind(), ProviderKind::Mock);
        assert_eq!(provider.model().as_str(), "mock");

        let response = provider
            .complete(CompletionRequest {
                model: None,
                system: &[],
                messages: Context::empty(),
                tools: &[],
                max_tokens: 10,
                output_schema: None,
            })
            .await
            .unwrap();
        assert_eq!(response.content.len(), 1);
    }

    #[tokio::test]
    async fn an_arc_provider_forwards_calls() {
        let provider: std::sync::Arc<dyn Provider> = std::sync::Arc::new(MockProvider::new());
        assert_eq!(provider.kind(), ProviderKind::Mock);
        assert_eq!(provider.model().as_str(), "mock");

        let response = provider
            .complete(CompletionRequest {
                model: None,
                system: &[],
                messages: Context::empty(),
                tools: &[],
                max_tokens: 10,
                output_schema: None,
            })
            .await
            .unwrap();
        assert_eq!(response.content.len(), 1);
    }

    #[tokio::test]
    async fn the_default_stream_wraps_the_complete_response() {
        use futures_util::StreamExt;

        let provider = MockProvider::new();
        let mut events = provider
            .complete_stream(CompletionRequest {
                model: None,
                system: &[],
                messages: Context::empty(),
                tools: &[],
                max_tokens: 10,
                output_schema: None,
            })
            .await
            .unwrap();

        assert!(matches!(
            events.next().await,
            Some(Ok(StreamEvent::Finished(_)))
        ));
        assert!(events.next().await.is_none());
    }

    #[test]
    fn usage_adds_saturating() {
        let total = Usage {
            input_tokens: u32::MAX,
            output_tokens: 1,
        }
        .saturating_add(Usage {
            input_tokens: 1,
            output_tokens: 1,
        });
        assert_eq!(
            total,
            Usage {
                input_tokens: u32::MAX,
                output_tokens: 2,
            }
        );
    }
}
