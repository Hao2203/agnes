use std::collections::VecDeque;
use std::sync::Mutex;

use agnes_message::{ContentBlock, Message, Role, Text};
use async_trait::async_trait;

use crate::{
    CompletionRequest, CompletionResponse, ModelId, Provider, ProviderError, ProviderKind,
    StopReason, Usage,
};

const MOCK_MODEL: &str = "mock";

/// A deterministic provider that never touches the network.
///
/// Without a script it echoes the last user text back. With a script it pops
/// predetermined responses, which lets tests drive multi-step tool loops.
#[derive(Debug)]
pub struct MockProvider {
    model: ModelId,
    queue: Mutex<VecDeque<CompletionResponse>>,
}

impl MockProvider {
    /// Creates a provider that echoes the last user message.
    ///
    /// # Panics
    ///
    /// Panics if the compiled-in mock model name fails validation, which
    /// cannot happen for the constant used here.
    #[must_use]
    pub fn new() -> Self {
        Self {
            model: ModelId::try_from(MOCK_MODEL).expect("the mock model id is valid"),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Creates a provider that plays back `responses` before falling back to
    /// echoing.
    ///
    /// # Panics
    ///
    /// Panics if the compiled-in mock model name fails validation, which
    /// cannot happen for the constant used here.
    #[must_use]
    pub fn with_responses(responses: impl IntoIterator<Item = CompletionResponse>) -> Self {
        Self {
            model: ModelId::try_from(MOCK_MODEL).expect("the mock model id is valid"),
            queue: Mutex::new(responses.into_iter().collect()),
        }
    }

    fn next_response(&self, messages: &[Message]) -> CompletionResponse {
        let mut queue = self
            .queue
            .lock()
            .expect("mock provider queue is not poisoned");
        queue.pop_front().unwrap_or_else(|| echo(messages))
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn echo(messages: &[Message]) -> CompletionResponse {
    let text = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map_or_else(Text::default, join_text);
    let text = if text.is_empty() {
        Text::from("(mock provider received no text)")
    } else {
        text
    };
    CompletionResponse {
        content: vec![ContentBlock::Text { text }],
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }
}

fn join_text(message: &Message) -> Text {
    let mut buffer = String::new();
    for block in &message.content {
        if let ContentBlock::Text { text } = block {
            buffer.push_str(text.as_str());
        }
    }
    Text::from(buffer)
}

#[async_trait]
impl Provider for MockProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(self.next_response(request.messages.as_slice()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::{ContentBlock, Context, Message, Role, Text};

    use crate::{CompletionRequest, CompletionResponse, Provider, StopReason, Usage};

    use super::MockProvider;

    fn user_message(value: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
        }
    }

    fn request(messages: &[Message]) -> CompletionRequest<'_> {
        CompletionRequest {
            model: None,
            system: &[],
            messages: Context::new(messages),
            tools: &[],
            max_tokens: 100,
            output_schema: None,
        }
    }

    #[tokio::test]
    async fn echoes_the_last_user_message() {
        let provider = MockProvider::new();
        let messages = [user_message("你好")];
        let response = provider.complete(request(&messages)).await.unwrap();
        match &response.content[0] {
            ContentBlock::Text { text } => assert_eq!(text.as_str(), "你好"),
            other => panic!("unexpected block: {other:?}"),
        }
        assert_eq!(response.stop_reason, StopReason::EndTurn);
    }

    #[tokio::test]
    async fn plays_scripted_responses_then_echoes() {
        let scripted = CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from("scripted"),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        };
        let provider = MockProvider::with_responses([scripted]);
        let messages = [user_message("echo")];

        let first = provider.complete(request(&messages)).await.unwrap();
        assert_eq!(
            first.content,
            vec![ContentBlock::Text {
                text: Text::from("scripted")
            }]
        );

        let second = provider.complete(request(&messages)).await.unwrap();
        assert_eq!(
            second.content,
            vec![ContentBlock::Text {
                text: Text::from("echo")
            }]
        );
    }
}
