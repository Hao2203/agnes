//! A runtime-selected built-in provider backend.

use async_trait::async_trait;

use crate::{
    CompletionRequest, CompletionResponse, CompletionStream, MockProvider, ModelId, Provider,
    ProviderCapabilities, ProviderError, ProviderKind,
};

#[cfg(feature = "anthropic")]
use crate::AnthropicProvider;
#[cfg(feature = "openai")]
use crate::OpenAiProvider;

/// A built-in provider selected at runtime.
///
/// Use this when the backend comes from configuration rather than from the
/// call site. Callers that already hold a specific provider should name its
/// type directly instead.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProviderBackend {
    /// The offline deterministic provider.
    Mock(MockProvider),
    /// The Anthropic Messages API.
    #[cfg(feature = "anthropic")]
    Anthropic(AnthropicProvider),
    /// An OpenAI-compatible Chat Completions API.
    #[cfg(feature = "openai")]
    OpenAi(OpenAiProvider),
}

#[async_trait]
impl Provider for ProviderBackend {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        match self {
            Self::Mock(provider) => provider.complete(request).await,
            #[cfg(feature = "anthropic")]
            Self::Anthropic(provider) => provider.complete(request).await,
            #[cfg(feature = "openai")]
            Self::OpenAi(provider) => provider.complete(request).await,
        }
    }

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        match self {
            Self::Mock(provider) => provider.complete_stream(request).await,
            #[cfg(feature = "anthropic")]
            Self::Anthropic(provider) => provider.complete_stream(request).await,
            #[cfg(feature = "openai")]
            Self::OpenAi(provider) => provider.complete_stream(request).await,
        }
    }

    fn model(&self) -> &ModelId {
        match self {
            Self::Mock(provider) => provider.model(),
            #[cfg(feature = "anthropic")]
            Self::Anthropic(provider) => provider.model(),
            #[cfg(feature = "openai")]
            Self::OpenAi(provider) => provider.model(),
        }
    }

    fn kind(&self) -> ProviderKind {
        match self {
            Self::Mock(provider) => provider.kind(),
            #[cfg(feature = "anthropic")]
            Self::Anthropic(provider) => provider.kind(),
            #[cfg(feature = "openai")]
            Self::OpenAi(provider) => provider.kind(),
        }
    }

    fn capabilities(&self) -> ProviderCapabilities {
        match self {
            Self::Mock(provider) => provider.capabilities(),
            #[cfg(feature = "anthropic")]
            Self::Anthropic(provider) => provider.capabilities(),
            #[cfg(feature = "openai")]
            Self::OpenAi(provider) => provider.capabilities(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{MockProvider, Provider, ProviderKind};

    use super::ProviderBackend;

    #[test]
    fn mock_backend_reports_the_mock_kind() {
        let backend = ProviderBackend::Mock(MockProvider::new());
        assert_eq!(backend.kind(), ProviderKind::Mock);
        assert_eq!(backend.model().as_str(), "mock");
    }
}
