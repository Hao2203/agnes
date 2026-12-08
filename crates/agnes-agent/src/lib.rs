//! High-level agent assembly: a builder collects a provider, tools, history,
//! and prompt settings, then [`Agent::run_turn`] drives the tool-use loop.
//!
//! [`Agent::run_turn_as`] drives the same loop while constraining the final
//! answer to a JSON Schema generated from a Rust type.

mod schema;

use std::num::NonZeroU32;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

/// Token budget used when [`AgentBuilder::max_output`] is not called.
pub const DEFAULT_MAX_OUTPUT: u32 = 1_024;

enum ProviderChoice {
    Config(ProviderConfig),
    Instance(Box<dyn Provider>),
}

/// Configures and builds an [`Agent`].
///
/// Defaults: the offline mock provider, no tools, empty history, a 1024-token
/// output budget, and no system prompt.
pub struct AgentBuilder {
    provider: ProviderChoice,
    tools: Vec<Arc<dyn Tool>>,
    history: History,
    max_output: u32,
    system_prompt: Option<Prompt>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self {
            provider: ProviderChoice::Config(ProviderConfig::default()),
            tools: Vec::new(),
            history: History::default(),
            max_output: DEFAULT_MAX_OUTPUT,
            system_prompt: None,
        }
    }
}

impl AgentBuilder {
    /// Selects the provider backend.
    #[must_use]
    pub fn with_provider(mut self, provider: ProviderConfig) -> Self {
        self.provider = ProviderChoice::Config(provider);
        self
    }

    /// Uses an already constructed provider, such as a scripted
    /// [`MockProvider`].
    #[must_use]
    pub fn with_provider_instance(mut self, provider: impl Provider + 'static) -> Self {
        self.provider = ProviderChoice::Instance(Box::new(provider));
        self
    }

    /// Adds tools the model may call, in the given order.
    #[must_use]
    pub fn with_tools<I, T>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Tool + 'static,
    {
        self.tools.extend(
            tools
                .into_iter()
                .map(|tool| Arc::new(tool) as Arc<dyn Tool>),
        );
        self
    }

    /// Seeds the conversation with existing messages.
    #[must_use]
    pub fn with_history(mut self, history: History) -> Self {
        self.history = history;
        self
    }

    /// Sets the per-response output token budget.
    #[must_use]
    pub fn max_output(mut self, max_output: u32) -> Self {
        self.max_output = max_output;
        self
    }

    /// Sets the system prompt sent with every request.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.system_prompt = Some(prompt);
        self
    }

    /// Validates the configuration and builds the agent.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] when the output budget is zero, the provider
    /// cannot be constructed, or a tool name is invalid or duplicated.
    pub fn build(self) -> Result<Agent, BuildError> {
        let max_tokens = NonZeroU32::new(self.max_output).ok_or(BuildError::InvalidMaxOutput)?;
        let provider = match self.provider {
            ProviderChoice::Config(config) => config.build()?,
            ProviderChoice::Instance(provider) => provider,
        };
        let tools = ToolRegistry::from_shared(self.tools)?;
        Ok(Agent {
            provider,
            tools,
            engine: TurnEngine::new(max_tokens),
            history: self.history,
            system_prompt: self.system_prompt,
        })
    }
}

/// A configured agent that remembers its conversation across turns.
pub struct Agent {
    provider: Box<dyn Provider>,
    tools: ToolRegistry,
    engine: TurnEngine,
    history: History,
    system_prompt: Option<Prompt>,
}

impl Agent {
    /// Runs one user turn, including any tool calls the model requests.
    ///
    /// Every message produced during the turn is appended to the agent's
    /// history.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError`] when the provider fails or the model never stops
    /// calling tools.
    pub async fn run_turn(&mut self, prompt: Prompt) -> Result<TurnResult, TurnError> {
        self.engine
            .run(
                self.provider.as_ref(),
                &self.tools,
                &mut self.history,
                self.system_prompt.as_ref(),
                &prompt,
            )
            .await
    }

    /// Runs one turn and parses the final answer into `T`.
    ///
    /// The JSON Schema is generated from `T` and sent with every request. If
    /// the final text does not decode into `T`, one repair turn is attempted
    /// before the error is returned.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Turn`] when the provider fails,
    /// [`AgentError::Output`] when the model refuses, is truncated, or still
    /// does not match the schema after one repair turn, and
    /// [`AgentError::Schema`] when the schema cannot be serialized.
    pub async fn run_turn_as<T>(&mut self, prompt: Prompt) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let schema = schema::for_type::<T>().map_err(|error| AgentError::Schema {
            message: Text::from(error.to_string()),
        })?;
        let result = self.run_structured(prompt, &schema).await?;
        match result.parse::<T>() {
            Ok(value) => Ok(StructuredTurn { value, result }),
            Err(StructuredOutputError::InvalidJson { message }) => {
                let repair = repair_prompt(message.as_str())?;
                let result = self.run_structured(repair, &schema).await?;
                let value = result.parse::<T>()?;
                Ok(StructuredTurn { value, result })
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Runs one turn with a caller-supplied schema and parses the final answer
    /// into `T`.
    ///
    /// The schema is sanitized for Anthropic structured outputs before use.
    ///
    /// # Errors
    ///
    /// Same as [`Agent::run_turn_as`], without the repair turn.
    pub async fn run_turn_with_schema<T>(
        &mut self,
        prompt: Prompt,
        schema: Value,
    ) -> Result<StructuredTurn<T>, AgentError>
    where
        T: DeserializeOwned,
    {
        let mut schema = schema;
        schema::sanitize(&mut schema);
        let result = self.run_structured(prompt, &schema).await?;
        let value = result.parse::<T>()?;
        Ok(StructuredTurn { value, result })
    }

    async fn run_structured(
        &mut self,
        prompt: Prompt,
        schema: &Value,
    ) -> Result<TurnResult, TurnError> {
        self.engine
            .run_with_schema(
                self.provider.as_ref(),
                &self.tools,
                &mut self.history,
                self.system_prompt.as_ref(),
                &prompt,
                Some(schema),
            )
            .await
    }

    /// The accumulated conversation.
    #[must_use]
    pub fn history(&self) -> &History {
        &self.history
    }

    /// The registered tools.
    #[must_use]
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// The active provider backend.
    #[must_use]
    pub fn provider(&self) -> &dyn Provider {
        self.provider.as_ref()
    }
}

/// A structured turn's parsed value together with its transcript.
#[derive(Debug)]
pub struct StructuredTurn<T> {
    /// The value parsed from the final model response.
    pub value: T,
    /// The full turn, including tool calls and token usage.
    pub result: TurnResult,
}

fn repair_prompt(problem: &str) -> Result<Prompt, AgentError> {
    let message = format!(
        "上一次输出无法解析为要求的 JSON（{problem}）。请只输出符合 JSON Schema 的单个 JSON 值，不要包含解释或 Markdown 代码块。"
    );
    Prompt::try_from(message).map_err(AgentError::from)
}

/// Failures returned by [`AgentBuilder::build`].
#[derive(Debug, Error)]
pub enum BuildError {
    /// The output token budget must be positive.
    #[error("max_output must be greater than zero")]
    InvalidMaxOutput,
    /// The provider could not be constructed.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// A tool name was invalid or duplicated.
    #[error(transparent)]
    Tools(#[from] RegistryError),
}

/// Failures returned by the structured turn methods.
#[derive(Debug, Error)]
pub enum AgentError {
    /// The turn itself failed.
    #[error(transparent)]
    Turn(#[from] TurnError),
    /// The final text did not satisfy the requested output shape.
    #[error(transparent)]
    Output(#[from] StructuredOutputError),
    /// The repair prompt could not be constructed.
    #[error(transparent)]
    Prompt(#[from] PromptError),
    /// The JSON Schema could not be serialized.
    #[error("could not serialize the JSON schema: {message}")]
    Schema {
        /// The serialization failure.
        message: Text,
    },
}

pub use agnes_history::History;
pub use agnes_message::{ContentBlock, Message, Prompt, PromptError, Role, Text, ToolId, ToolName};
pub use agnes_provider::{
    CompletionRequest, CompletionResponse, MockProvider, ModelId, Provider, ProviderConfig,
    ProviderConfigError, ProviderError, ProviderKind, StopReason, Usage,
};
pub use agnes_tool::{Read, RegistryError, Tool, ToolError, ToolRegistry};
pub use agnes_turn::{
    StructuredOutputError, ToolCall, ToolCallRecord, TurnEngine, TurnError, TurnResult,
};

#[cfg(test)]
mod tests {
    use agnes_message::{ContentBlock, Prompt, Text};
    use agnes_provider::{CompletionResponse, StopReason, Usage};
    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::{
        AgentBuilder, AgentError, BuildError, MockProvider, StructuredOutputError, StructuredTurn,
    };

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct Weather {
        city: String,
        temperature_c: f64,
    }

    fn text_response(value: &str, stop_reason: StopReason) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
            stop_reason,
            usage: Usage::default(),
        }
    }

    fn structured_agent(provider: MockProvider) -> super::Agent {
        AgentBuilder::default()
            .with_provider_instance(provider)
            .max_output(200)
            .build()
            .expect("the test agent builds")
    }

    #[test]
    fn rejects_a_zero_output_budget() {
        assert!(matches!(
            AgentBuilder::default().max_output(0).build(),
            Err(BuildError::InvalidMaxOutput)
        ));
    }

    #[tokio::test]
    async fn mock_agent_echoes_and_remembers_the_conversation() {
        let mut agent = AgentBuilder::default()
            .max_output(100)
            .with_system_prompt(Prompt::try_from("be helpful").unwrap())
            .build()
            .unwrap();

        let result = agent
            .run_turn(Prompt::try_from("你好").unwrap())
            .await
            .unwrap();

        assert_eq!(result.final_text.as_str(), "你好");
        assert!(result.tool_calls.is_empty());
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn parses_structured_output() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"北京","temperature_c":21.5}"#,
            StopReason::EndTurn,
        )]);
        let mut agent = structured_agent(provider);

        let out: StructuredTurn<Weather> = agent
            .run_turn_as(Prompt::try_from("北京天气").unwrap())
            .await
            .unwrap();

        assert_eq!(
            out.value,
            Weather {
                city: "北京".to_owned(),
                temperature_c: 21.5,
            }
        );
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn repairs_one_invalid_response() {
        let provider = MockProvider::with_responses([
            text_response("not json", StopReason::EndTurn),
            text_response(
                r#"{"city":"上海","temperature_c":18.0}"#,
                StopReason::EndTurn,
            ),
        ]);
        let mut agent = structured_agent(provider);

        let out: StructuredTurn<Weather> = agent
            .run_turn_as(Prompt::try_from("上海天气").unwrap())
            .await
            .unwrap();

        assert_eq!(out.value.city, "上海");
        assert_eq!(agent.history().len(), 4);
    }

    #[tokio::test]
    async fn reports_refusals_without_retrying() {
        let provider = MockProvider::with_responses([text_response("", StopReason::Refusal)]);
        let mut agent = structured_agent(provider);

        let error = agent
            .run_turn_as::<Weather>(Prompt::try_from("北京天气").unwrap())
            .await
            .expect_err("a refusal is not parseable");
        assert!(matches!(
            error,
            AgentError::Output(StructuredOutputError::Refused)
        ));
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn reports_truncation() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"北京""#,
            StopReason::MaxTokens,
        )]);
        let mut agent = structured_agent(provider);

        let error = agent
            .run_turn_as::<Weather>(Prompt::try_from("北京天气").unwrap())
            .await
            .expect_err("truncated output cannot be used");
        assert!(matches!(
            error,
            AgentError::Output(StructuredOutputError::Truncated)
        ));
    }

    #[tokio::test]
    async fn accepts_a_caller_supplied_schema() {
        let provider = MockProvider::with_responses([text_response(
            r#"{"city":"广州","temperature_c":30.0}"#,
            StopReason::EndTurn,
        )]);
        let mut agent = structured_agent(provider);
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "city": {"type": "string", "minLength": 1},
                "temperature_c": {"type": "number"}
            },
            "required": ["city", "temperature_c"]
        });

        let out: StructuredTurn<Weather> = agent
            .run_turn_with_schema(Prompt::try_from("广州天气").unwrap(), schema)
            .await
            .unwrap();

        assert_eq!(out.value.city, "广州");
    }
}
