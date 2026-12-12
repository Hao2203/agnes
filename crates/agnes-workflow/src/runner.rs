//! The seam between the workflow runtime and whatever supplies subagents.
//!
//! The runtime will depend on [`SubagentRunner`] rather than on `AgentSpec`
//! directly, so a future interpreted author surface can call the same
//! primitive. v1 ships the trait and its data types; the runtime wiring lands
//! with S3-light.

use std::fmt;
use std::sync::Arc;

use agnes_agent::{AgentSpec, Prompt, RequestContext};
use agnes_provider::{ModelId, Provider, ProviderFactory, Usage};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::AgentCallError;

/// A provider-independent description of one subagent call.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentRequest {
    /// The user prompt.
    pub prompt: Prompt,
    /// Optional system prompt for this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<Prompt>,
    /// Optional model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// When set, the answer must match this JSON Schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Human-readable label for events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Per-response output token budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
}

impl SubagentRequest {
    /// Creates a request for `prompt`.
    #[must_use]
    pub fn new(prompt: Prompt) -> Self {
        Self {
            prompt,
            system: None,
            model: None,
            output_schema: None,
            label: None,
            max_output: None,
        }
    }

    /// Sets the system prompt for this call.
    #[must_use]
    pub fn with_system(mut self, system: Prompt) -> Self {
        self.system = Some(system);
        self
    }

    /// Requests a model for this call.
    #[must_use]
    pub fn with_model(mut self, model: ModelId) -> Self {
        self.model = Some(model);
        self
    }

    /// Constrains the answer to `schema`.
    #[must_use]
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Sets the label shown in events.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the per-response output token budget.
    #[must_use]
    pub fn with_max_output(mut self, max_output: u32) -> Self {
        self.max_output = Some(max_output);
        self
    }
}

/// The result of one subagent call.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentOutput {
    /// The final answer text.
    pub text: String,
    /// The parsed structured value, when a schema was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// Token usage of the call.
    pub usage: Usage,
}

impl SubagentOutput {
    /// Creates a text output with its usage.
    #[must_use]
    pub fn new(text: impl Into<String>, usage: Usage) -> Self {
        Self {
            text: text.into(),
            value: None,
            usage,
        }
    }

    /// Attaches a parsed structured value.
    #[must_use]
    pub fn with_value(mut self, value: Value) -> Self {
        self.value = Some(value);
        self
    }
}

/// Runs one isolated subagent call.
#[async_trait]
pub trait SubagentRunner: Send + Sync {
    /// Runs `request` against a fresh conversation.
    ///
    /// `context` carries the run's cancellation signal, deadline, trace id,
    /// and host extensions into the subagent's tools, observers, and policies.
    ///
    /// # Errors
    ///
    /// Returns [`AgentCallError`] when the call is cancelled, rejected by a
    /// limit, or fails in the provider or tool loop.
    async fn run(
        &self,
        context: &RequestContext,
        request: SubagentRequest,
    ) -> Result<SubagentOutput, AgentCallError>;
}

/// The default [`SubagentRunner`]: runs an [`AgentSpec`] against a provider
/// factory.
///
/// Each call gets a fresh history. A request's `system` replaces the spec's
/// system prompt for that call, `model` selects a provider through the
/// factory, and `output_schema` asks for structured text that is decoded into
/// [`SubagentOutput::value`].
pub struct AgentSpecRunner {
    spec: AgentSpec,
    providers: Arc<dyn ProviderFactory>,
}

impl fmt::Debug for AgentSpecRunner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSpecRunner")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl AgentSpecRunner {
    /// Creates a runner that selects providers from `providers`.
    #[must_use]
    pub fn new(spec: AgentSpec, providers: Arc<dyn ProviderFactory>) -> Self {
        Self { spec, providers }
    }

    /// Creates a runner that always uses `provider`.
    #[must_use]
    pub fn with_provider(spec: AgentSpec, provider: Arc<dyn Provider>) -> Self {
        Self::new(spec, Arc::new(FixedProviderFactory(provider)))
    }

    /// The specification this runner executes.
    #[must_use]
    pub fn spec(&self) -> &AgentSpec {
        &self.spec
    }
}

#[async_trait]
impl SubagentRunner for AgentSpecRunner {
    async fn run(
        &self,
        context: &RequestContext,
        request: SubagentRequest,
    ) -> Result<SubagentOutput, AgentCallError> {
        let mut spec = match &request.system {
            Some(system) => self.spec.with_system_prompt(Some(system))?,
            None => self.spec.clone(),
        };
        if let Some(max_output) = request.max_output {
            spec = spec.with_max_output(max_output)?;
        }
        let provider = self.providers.for_model(request.model.as_ref());
        if let Some(schema) = request.output_schema {
            let run = spec
                .run_once_with_schema_and_context::<Value, _>(
                    provider.as_ref(),
                    context,
                    request.prompt,
                    schema,
                )
                .await?;
            Ok(
                SubagentOutput::new(run.result.final_text.as_str(), run.result.usage)
                    .with_value(run.value),
            )
        } else {
            let run = spec
                .run_once_with_context(provider.as_ref(), context, request.prompt)
                .await?;
            Ok(SubagentOutput::new(
                run.result.final_text.as_str(),
                run.result.usage,
            ))
        }
    }
}

/// Adapts a single provider to the factory interface, ignoring model requests.
struct FixedProviderFactory(Arc<dyn Provider>);

impl ProviderFactory for FixedProviderFactory {
    fn for_model(&self, _model: Option<&ModelId>) -> Arc<dyn Provider> {
        Arc::clone(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use agnes_agent::Prompt;
    use agnes_provider::Usage;
    use serde_json::json;

    use super::{SubagentOutput, SubagentRequest};

    #[test]
    fn requests_round_trip_as_json() {
        let request = SubagentRequest::new(Prompt::try_from("review src/lib.rs").unwrap())
            .with_label("review")
            .with_max_output(512);
        let encoded = serde_json::to_string(&request).unwrap();
        let decoded: SubagentRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn outputs_round_trip_as_json() {
        let output = SubagentOutput::new(
            "ok",
            Usage {
                input_tokens: 3,
                output_tokens: 4,
            },
        )
        .with_value(json!({"ok": true}));
        let encoded = serde_json::to_string(&output).unwrap();
        let decoded: SubagentOutput = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, output);
    }
}
