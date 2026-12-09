//! Drives a single agent turn: request a completion, run any tools the model
//! asks for, feed the results back, and repeat until the model answers.

use std::fmt;
use std::num::NonZeroU32;

use agnes_history::History;
use agnes_message::{ContentBlock, Message, Prompt, Role, Text, ToolId, ToolName};
use agnes_provider::{CompletionRequest, Provider, ProviderError, StopReason, Usage};
use agnes_tool::ToolRegistry;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

/// Default cap on model round trips inside one turn.
pub const DEFAULT_MAX_ITERATIONS: usize = 16;

/// One tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Identifier assigned by the provider.
    pub id: ToolId,
    /// Name of the requested tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
}

/// The recorded outcome of one tool invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRecord {
    /// Name of the invoked tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
    /// What the tool returned, or the error it reported.
    pub output: Text,
    /// Whether the tool failed.
    pub is_error: bool,
}

/// The outcome of one full turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    /// Text produced by the final model response.
    pub final_text: Text,
    /// Every tool invocation made during the turn, in order.
    pub tool_calls: Vec<ToolCallRecord>,
    /// Why the final response stopped.
    pub stop_reason: StopReason,
    /// Token usage summed over every provider round trip in the turn.
    pub usage: Usage,
}

impl fmt::Display for TurnResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.final_text.as_str())
    }
}

impl TurnResult {
    /// Parses the final response text as JSON into `T`.
    ///
    /// # Errors
    ///
    /// Returns [`StructuredOutputError::Refused`] or
    /// [`StructuredOutputError::Truncated`] when the stop reason means the
    /// output cannot match the schema, and
    /// [`StructuredOutputError::InvalidJson`] when the text cannot be decoded.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, StructuredOutputError> {
        match self.stop_reason {
            StopReason::Refusal => return Err(StructuredOutputError::Refused),
            StopReason::MaxTokens => return Err(StructuredOutputError::Truncated),
            _ => {}
        }
        serde_json::from_str(self.final_text.as_str()).map_err(|error| {
            StructuredOutputError::InvalidJson {
                message: Text::from(error.to_string()),
            }
        })
    }
}

/// Runs turns against a provider with a fixed token budget.
#[derive(Debug, Clone)]
pub struct TurnEngine {
    max_tokens: NonZeroU32,
    max_iterations: usize,
}

impl TurnEngine {
    /// Creates an engine.
    #[must_use]
    pub fn new(max_tokens: NonZeroU32) -> Self {
        Self {
            max_tokens,
            max_iterations: DEFAULT_MAX_ITERATIONS,
        }
    }

    /// Overrides the round-trip cap.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    /// The per-response output token budget.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens.get()
    }

    /// The round-trip cap.
    #[must_use]
    pub fn max_iterations(&self) -> usize {
        self.max_iterations
    }

    /// Runs one turn, appending every message to `history`.
    ///
    /// The loop stops when the model answers without requesting tools, when
    /// the provider fails, or after [`TurnEngine::with_max_iterations`] round
    /// trips.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError::Provider`] when the backend fails and
    /// [`TurnError::TooManyIterations`] when the model keeps calling tools
    /// without producing a final answer.
    pub async fn run<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        history: &mut History,
        system: Option<&Prompt>,
        prompt: &Prompt,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.run_with_schema(provider, tools, history, system, prompt, None)
            .await
    }

    /// Runs one turn and, when `output_schema` is set, asks the provider to
    /// constrain the final response to that JSON Schema.
    ///
    /// The schema is sent with every request in the tool loop, so intermediate
    /// tool calls stay available while the final answer remains constrained.
    ///
    /// # Errors
    ///
    /// Same as [`TurnEngine::run`].
    pub async fn run_with_schema<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        history: &mut History,
        system: Option<&Prompt>,
        prompt: &Prompt,
        output_schema: Option<&Value>,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        history.push_user_text(prompt.clone().into());

        let mut records = Vec::new();
        let mut usage = Usage::default();
        for _ in 0..self.max_iterations {
            let response = {
                let request = CompletionRequest {
                    system: system.map(Prompt::as_str),
                    messages: history.context(),
                    tools: tools.specs(),
                    max_tokens: self.max_tokens.get(),
                    output_schema,
                };
                provider.complete(request).await?
            };
            usage += response.usage;
            let final_text = text_of(&response.content);
            let calls: Vec<ToolCall> = response
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => Some(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    }),
                    _ => None,
                })
                .collect();
            history.push(Message {
                role: Role::Assistant,
                content: response.content,
            });

            if calls.is_empty() {
                return Ok(TurnResult {
                    final_text,
                    tool_calls: records,
                    stop_reason: response.stop_reason,
                    usage,
                });
            }

            let mut result_blocks = Vec::with_capacity(calls.len());
            for call in calls {
                let ToolCall { id, name, input } = call;
                let (output, is_error) = execute(tools, &name, input.clone()).await;
                records.push(ToolCallRecord {
                    name,
                    input,
                    output: output.clone(),
                    is_error,
                });
                result_blocks.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: output,
                    is_error,
                });
            }
            history.push(Message {
                role: Role::User,
                content: result_blocks,
            });
        }

        Err(TurnError::TooManyIterations {
            limit: self.max_iterations,
        })
    }
}

/// Failures returned when parsing a structured turn result.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum StructuredOutputError {
    /// The model declined the request.
    #[error("model refused the request")]
    Refused,
    /// The output token budget was exhausted before the JSON was complete.
    #[error("output was truncated by max_tokens")]
    Truncated,
    /// The final text was not JSON of the requested shape.
    #[error("model output did not match the schema: {message}")]
    InvalidJson {
        /// The decoding failure.
        message: Text,
    },
}

async fn execute(tools: &ToolRegistry, name: &ToolName, input: Value) -> (Text, bool) {
    let Some(tool) = tools.get(name) else {
        return (Text::from(format!("unknown tool `{name}`")), true);
    };
    match tool.call(input).await {
        Ok(output) => (output, false),
        Err(error) => (Text::from(error.to_string()), true),
    }
}

fn text_of(content: &[ContentBlock]) -> Text {
    let mut buffer = String::new();
    for block in content {
        if let ContentBlock::Text { text } = block {
            buffer.push_str(text.as_str());
        }
    }
    Text::from(buffer)
}

/// Failures that abort a turn.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum TurnError {
    /// The provider could not complete the request.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// The model kept requesting tools without finishing.
    #[error("gave up after {limit} model round trips without a final answer")]
    TooManyIterations {
        /// The configured round-trip cap.
        limit: usize,
    },
}

#[cfg(test)]
mod tests {
    use agnes_history::History;
    use agnes_message::{ContentBlock, Prompt, Text, ToolId, ToolName};
    use agnes_provider::{CompletionResponse, MockProvider, StopReason, Usage};

    use agnes_tool::{Tool, ToolError};
    use async_trait::async_trait;
    use serde_json::{Value, json};

    use std::num::NonZeroU32;

    use super::{ToolRegistry, TurnEngine, TurnError};

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &'static str {
            "Echo"
        }

        fn description(&self) -> &'static str {
            "returns the `value` field"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object", "properties": {"value": {"type": "string"}}})
        }

        async fn call(&self, input: Value) -> Result<Text, ToolError> {
            let value = input.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Text::from(value))
        }
    }

    fn text_response(value: &str) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    fn tool_use_response(id: &str, name: &str, input: Value) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::ToolUse {
                id: ToolId::try_from(id).unwrap(),
                name: ToolName::try_from(name).unwrap(),
                input,
            }],
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        }
    }

    fn engine(max_iterations: usize) -> TurnEngine {
        TurnEngine::new(NonZeroU32::new(100).unwrap()).with_max_iterations(max_iterations)
    }

    #[tokio::test]
    async fn runs_the_tool_loop_and_returns_final_text() {
        let provider = MockProvider::with_responses([
            tool_use_response("call_1", "Echo", json!({"value": "hi"})),
            text_response("done"),
        ]);
        let tools = ToolRegistry::new([Echo]).unwrap();
        let mut history = History::new();
        let prompt = Prompt::try_from("please echo").unwrap();

        let result = engine(16)
            .run(&provider, &tools, &mut history, None, &prompt)
            .await
            .unwrap();

        assert_eq!(result.final_text.as_str(), "done");
        assert_eq!(result.stop_reason, StopReason::EndTurn);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name.as_str(), "Echo");
        assert_eq!(result.tool_calls[0].output.as_str(), "hi");
        assert!(!result.tool_calls[0].is_error);
        assert_eq!(history.len(), 4);
        match &history.messages()[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content.as_str(), "hi");
                assert!(!is_error);
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sums_usage_across_provider_round_trips() {
        let mut first = tool_use_response("call_1", "Echo", json!({"value": "hi"}));
        first.usage = Usage {
            input_tokens: 10,
            output_tokens: 2,
        };
        let mut second = text_response("done");
        second.usage = Usage {
            input_tokens: 5,
            output_tokens: 3,
        };

        let provider = MockProvider::with_responses([first, second]);
        let tools = ToolRegistry::new([Echo]).unwrap();
        let mut history = History::new();
        let prompt = Prompt::try_from("please echo").unwrap();

        let result = engine(16)
            .run(&provider, &tools, &mut history, None, &prompt)
            .await
            .unwrap();

        assert_eq!(
            result.usage,
            Usage {
                input_tokens: 15,
                output_tokens: 5,
            }
        );
    }

    #[tokio::test]
    async fn reports_unknown_tools_back_to_the_model() {
        let provider =
            MockProvider::with_responses([tool_use_response("call_1", "Missing", json!({}))]);
        let tools = ToolRegistry::new([Echo]).unwrap();
        let mut history = History::new();
        let prompt = Prompt::try_from("call a tool").unwrap();

        let result = engine(16)
            .run(&provider, &tools, &mut history, None, &prompt)
            .await
            .unwrap();

        assert_eq!(result.tool_calls.len(), 1);
        assert!(result.tool_calls[0].is_error);
        assert!(
            result.tool_calls[0]
                .output
                .as_str()
                .contains("unknown tool")
        );
    }

    #[tokio::test]
    async fn stops_after_the_iteration_cap() {
        let provider = MockProvider::with_responses([
            tool_use_response("call_1", "Echo", json!({"value": "a"})),
            tool_use_response("call_2", "Echo", json!({"value": "b"})),
        ]);
        let tools = ToolRegistry::new([Echo]).unwrap();
        let mut history = History::new();
        let prompt = Prompt::try_from("loop").unwrap();

        let error = engine(2)
            .run(&provider, &tools, &mut history, None, &prompt)
            .await
            .expect_err("the turn should hit the iteration cap");
        assert!(matches!(error, TurnError::TooManyIterations { limit: 2 }));
    }
}
