//! Summarization capability: the trait context policies call, its object-safe
//! handle, and the provider-backed adapter.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use agnes_message::{ContentBlock, Context, Message, Text};
use agnes_provider::{CompletionRequest, ModelId, Provider, ProviderError, SystemBlock, Usage};
use async_trait::async_trait;
use thiserror::Error;

/// A request to summarize messages.
#[derive(Debug)]
pub struct SummarizeRequest<'a> {
    /// Messages to summarize.
    pub messages: &'a [Message],
    /// Model to ask.
    pub model: &'a str,
    /// Output token cap.
    pub max_output_tokens: u32,
    /// Stable key the host may use for caching.
    pub idempotency_key: &'a str,
}

/// The result of a summarization request.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    /// Summary text.
    pub text: Text,
    /// Model that produced it.
    pub model: Text,
    /// Tokens consumed.
    pub usage: Usage,
}

/// Failures a summarizer can report.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SummarizeError {
    /// The summarizer is not available.
    #[error("The summarizer is unavailable: {message}.")]
    Unavailable {
        /// Description of the problem.
        message: Text,
    },
    /// The summarizer failed.
    #[error("The summarizer failed: {message}.")]
    Failed {
        /// Description of the problem.
        message: Text,
    },
    /// The summarizer model id was invalid.
    #[error("The summarizer model id is invalid.")]
    InvalidModel {
        /// Why validation failed.
        #[source]
        source: agnes_provider::ModelIdError,
    },
    /// The provider request made by the summarizer failed.
    #[error("The summarizer's provider request failed.")]
    Provider {
        /// The provider failure.
        #[source]
        source: ProviderError,
    },
    /// The summarizer returned unusable output.
    #[error("The summarizer returned invalid output: {message}.")]
    InvalidOutput {
        /// Description of the problem.
        message: Text,
    },
    /// The provider rejected the request as exceeding its context window.
    ///
    /// Policies may retry with less input; the kernel has no other use for
    /// this category.
    #[error("The summarizer context overflowed: {message}.")]
    Overflow {
        /// Description of the problem.
        message: Text,
    },
}

/// Produces summaries on behalf of a context policy.
pub trait Summarizer: Send + Sync {
    /// Summarizes `messages`.
    fn summarize(
        &self,
        request: SummarizeRequest<'_>,
    ) -> impl Future<Output = Result<Summary, SummarizeError>> + Send;
}

impl<T> Summarizer for Arc<T>
where
    T: Summarizer + ?Sized,
{
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError> {
        (**self).summarize(request).await
    }
}

#[async_trait]
trait DynSummarizer: Send + Sync {
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError>;
}

#[async_trait]
impl<T> DynSummarizer for T
where
    T: Summarizer,
{
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError> {
        Summarizer::summarize(self, request).await
    }
}

/// A cloneable, object-safe summarizer handle.
#[derive(Clone)]
pub struct SummarizerHandle(Arc<dyn DynSummarizer>);

impl fmt::Debug for SummarizerHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SummarizerHandle")
            .finish_non_exhaustive()
    }
}

impl SummarizerHandle {
    /// Wraps a summarizer for runtime-polymorphic use.
    #[must_use]
    pub fn new<T>(summarizer: T) -> Self
    where
        T: Summarizer + 'static,
    {
        Self(Arc::new(summarizer))
    }

    /// Summarizes `messages`.
    ///
    /// # Errors
    ///
    /// Returns the summarizer's failure.
    pub async fn summarize(
        &self,
        request: SummarizeRequest<'_>,
    ) -> Result<Summary, SummarizeError> {
        self.0.summarize(request).await
    }
}

const SUMMARY_SYSTEM_PROMPT: &str =
    "Summarize the conversation for later context. Be concise and factual.";

/// Summarizes messages by calling a [`Provider`].
///
/// The summary preserves the messages' order and content; only the host's
/// context policy decides which messages to summarize and when.
pub struct ProviderSummarizer<P: Provider + ?Sized> {
    provider: Arc<P>,
}

impl<P: Provider + ?Sized> ProviderSummarizer<P> {
    /// Wraps `provider` as a summarizer.
    #[must_use]
    pub fn new(provider: Arc<P>) -> Self {
        Self { provider }
    }
}

impl<P: Provider + ?Sized> std::fmt::Debug for ProviderSummarizer<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderSummarizer")
            .field("provider", &self.provider.kind())
            .finish_non_exhaustive()
    }
}

impl<P> Summarizer for ProviderSummarizer<P>
where
    P: Provider + ?Sized + 'static,
{
    async fn summarize(&self, request: SummarizeRequest<'_>) -> Result<Summary, SummarizeError> {
        let model = ModelId::try_from(request.model)
            .map_err(|source| SummarizeError::InvalidModel { source })?;
        let system = [SystemBlock::new(SUMMARY_SYSTEM_PROMPT)];
        let completion = self
            .provider
            .complete(CompletionRequest {
                model: Some(&model),
                system: &system,
                messages: Context::new(request.messages),
                tools: &[],
                max_tokens: request.max_output_tokens,
                output_schema: None,
            })
            .await
            .map_err(|source| SummarizeError::Provider { source })?;
        let mut text = String::new();
        for block in &completion.content {
            if let ContentBlock::Text { text: block } = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(block.as_str());
            }
        }
        if text.is_empty() {
            return Err(SummarizeError::InvalidOutput {
                message: Text::from("the provider returned no text to summarize"),
            });
        }
        Ok(Summary {
            text: Text::from(text),
            model: Text::from(request.model),
            usage: completion.usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use agnes_message::{ContentBlock, Context, Message, Role, Text};
    use agnes_provider::{
        CompletionResponse, ModelId, Provider, ProviderError, ProviderKind, StopReason, Usage,
    };
    use async_trait::async_trait;

    use super::ProviderSummarizer;
    use super::{SummarizeError, SummarizeRequest, Summarizer};

    struct Captured {
        model: Option<String>,
        system: Vec<String>,
        messages: Vec<Message>,
        max_tokens: u32,
        tool_count: usize,
        has_schema: bool,
    }

    struct RecordingProvider {
        response: Result<CompletionResponse, ProviderError>,
        captured: Mutex<Option<Captured>>,
    }

    impl RecordingProvider {
        fn new(response: CompletionResponse) -> Arc<Self> {
            Arc::new(Self {
                response: Ok(response),
                captured: Mutex::new(None),
            })
        }

        fn failing(error: ProviderError) -> Arc<Self> {
            Arc::new(Self {
                response: Err(error),
                captured: Mutex::new(None),
            })
        }

        fn captured(&self) -> Captured {
            self.captured
                .lock()
                .expect("the capture is not poisoned")
                .take()
                .expect("the provider was called")
        }
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        async fn complete(
            &self,
            request: agnes_provider::CompletionRequest<'_>,
        ) -> Result<CompletionResponse, ProviderError> {
            *self.captured.lock().expect("the capture is not poisoned") = Some(Captured {
                model: request.model.map(|model| model.as_str().to_owned()),
                system: request
                    .system
                    .iter()
                    .map(|block| block.text.to_owned())
                    .collect(),
                messages: Context::new(request.messages.as_slice())
                    .as_slice()
                    .to_vec(),
                max_tokens: request.max_tokens,
                tool_count: request.tools.len(),
                has_schema: request.output_schema.is_some(),
            });
            match &self.response {
                Ok(response) => Ok(response.clone()),
                Err(error) => Err(ProviderError::Transport {
                    source: Box::new(std::io::Error::other(error.to_string())),
                }),
            }
        }

        fn model(&self) -> &ModelId {
            static MODEL: std::sync::OnceLock<ModelId> = std::sync::OnceLock::new();
            MODEL.get_or_init(|| ModelId::try_from("recording").unwrap())
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    fn response(blocks: Vec<ContentBlock>) -> CompletionResponse {
        CompletionResponse {
            content: blocks,
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 11,
                output_tokens: 5,
            },
        }
    }

    #[tokio::test]
    async fn summarizes_with_the_requested_model_and_messages() {
        let provider = RecordingProvider::new(response(vec![
            ContentBlock::Text {
                text: Text::from("first"),
            },
            ContentBlock::Text {
                text: Text::from("second"),
            },
        ]));
        let summarizer = ProviderSummarizer::new(Arc::clone(&provider));
        let messages = [message(Role::User, "hello"), message(Role::Assistant, "hi")];

        let summary = summarizer
            .summarize(SummarizeRequest {
                messages: &messages,
                model: "claude-test",
                max_output_tokens: 128,
                idempotency_key: "key",
            })
            .await
            .unwrap();

        assert_eq!(summary.text.as_str(), "first\nsecond");
        assert_eq!(summary.model.as_str(), "claude-test");
        assert_eq!(
            summary.usage,
            Usage {
                input_tokens: 11,
                output_tokens: 5,
            }
        );
        let captured = provider.captured();
        assert_eq!(captured.model.as_deref(), Some("claude-test"));
        assert_eq!(captured.messages, messages);
        assert_eq!(captured.max_tokens, 128);
        assert_eq!(captured.tool_count, 0);
        assert!(!captured.has_schema);
        assert_eq!(captured.system.len(), 1);
        assert!(captured.system[0].contains("Summarize the conversation"));
    }

    #[tokio::test]
    async fn maps_provider_errors_to_provider() {
        let provider = RecordingProvider::failing(ProviderError::Transport {
            source: Box::new(std::io::Error::other("offline")),
        });
        let summarizer = ProviderSummarizer::new(provider);
        let messages = [message(Role::User, "hello")];

        let error = summarizer
            .summarize(SummarizeRequest {
                messages: &messages,
                model: "claude-test",
                max_output_tokens: 16,
                idempotency_key: "key",
            })
            .await
            .unwrap_err();

        assert!(matches!(error, SummarizeError::Provider { .. }));
        assert_eq!(
            error.to_string(),
            "The summarizer's provider request failed."
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    #[tokio::test]
    async fn rejects_an_invalid_model_id() {
        let provider = RecordingProvider::new(response(Vec::new()));
        let summarizer = ProviderSummarizer::new(provider);
        let messages = [message(Role::User, "hello")];

        let error = summarizer
            .summarize(SummarizeRequest {
                messages: &messages,
                model: "not a model",
                max_output_tokens: 16,
                idempotency_key: "key",
            })
            .await
            .unwrap_err();

        assert!(matches!(error, SummarizeError::InvalidModel { .. }));
    }
}
