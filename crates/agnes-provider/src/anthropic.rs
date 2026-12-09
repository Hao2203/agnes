use std::fmt;
use std::time::Duration;

use agnes_message::{ContentBlock, Message, Text, ToolSpec};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{HeaderName, HeaderValue};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::{
    ApiKey, CompletionRequest, CompletionResponse, ModelId, Provider, ProviderError, ProviderKind,
    StopReason, Usage,
};

const ANTHROPIC_VERSION: &str = "2026-10-21";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ERROR_BODY: usize = 8_192;

/// How an Anthropic request authenticates.
#[derive(Debug)]
enum Auth {
    /// `x-api-key` header.
    ApiKey(ApiKey),
    /// `Authorization: Bearer` header, used by OAuth tokens.
    Bearer(ApiKey),
}

/// The Anthropic Messages API backend.
pub struct AnthropicProvider {
    client: Client,
    endpoint: Url,
    model: ModelId,
    auth: Auth,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnthropicProvider")
            .field("endpoint", &self.endpoint.host_str())
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// Builds a provider that authenticates with an `x-api-key` header.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when the base URL is invalid, a custom header
    /// cannot be parsed, or the HTTP client cannot be built.
    pub fn with_api_key(
        base_url: &str,
        model: ModelId,
        key: ApiKey,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        Self::new(base_url, model, Auth::ApiKey(key), headers)
    }

    /// Builds a provider that authenticates with a bearer token.
    ///
    /// # Errors
    ///
    /// Same as [`AnthropicProvider::with_api_key`].
    pub fn with_bearer_token(
        base_url: &str,
        model: ModelId,
        token: ApiKey,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        Self::new(base_url, model, Auth::Bearer(token), headers)
    }

    fn new(
        base_url: &str,
        model: ModelId,
        auth: Auth,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(transport_error)?;
        let endpoint = build_endpoint(base_url)?;
        let headers = headers
            .into_iter()
            .map(|(name, value)| {
                let parsed_name =
                    HeaderName::from_bytes(name.as_str().as_bytes()).map_err(|_| {
                        ProviderError::InvalidHeader {
                            value: name.clone(),
                        }
                    })?;
                let parsed_value = HeaderValue::from_str(value.as_str()).map_err(|_| {
                    ProviderError::InvalidHeader {
                        value: value.clone(),
                    }
                })?;
                Ok((parsed_name, parsed_value))
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        Ok(Self {
            client,
            endpoint,
            model,
            auth,
            headers,
        })
    }
}

fn build_endpoint(base_url: &str) -> Result<Url, ProviderError> {
    let trimmed = base_url.trim_end_matches('/');
    let candidate = format!("{trimmed}/v1/messages");
    let url = Url::parse(&candidate).map_err(|_| ProviderError::InvalidBaseUrl {
        value: Text::from(base_url),
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ProviderError::InvalidBaseUrl {
            value: Text::from(base_url),
        });
    }
    Ok(url)
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a ModelId,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "is_empty")]
    tools: &'a [ToolSpec],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
}

#[derive(Serialize)]
struct OutputConfig<'a> {
    format: OutputFormat<'a>,
}

#[derive(Serialize)]
struct OutputFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'a Value,
}

fn output_config(schema: Option<&Value>) -> Option<OutputConfig<'_>> {
    schema.map(|schema| OutputConfig {
        format: OutputFormat {
            kind: "json_schema",
            schema,
        },
    })
}

fn is_empty<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(default)]
    content: Vec<ContentBlock>,
    #[serde(default)]
    stop_reason: Option<Box<str>>,
    #[serde(default)]
    usage: WireUsage,
}

#[derive(Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let body = WireRequest {
            model: &self.model,
            max_tokens: request.max_tokens,
            system: request.system,
            messages: request.messages.as_slice(),
            tools: request.tools,
            output_config: output_config(request.output_schema),
        };
        let mut builder = self
            .client
            .post(self.endpoint.clone())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        for (name, value) in &self.headers {
            builder = builder.header(name.clone(), value.clone());
        }
        builder = match &self.auth {
            Auth::ApiKey(key) => builder.header("x-api-key", key.expose_secret()),
            Auth::Bearer(token) => builder
                .header("authorization", format!("Bearer {}", token.expose_secret()))
                .header("anthropic-beta", OAUTH_BETA),
        };

        let response = builder.send().await.map_err(transport_error)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.map_err(transport_error)?;
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body: Text::from(truncate(&body, MAX_ERROR_BODY)),
            });
        }

        let bytes = response.bytes().await.map_err(transport_error)?;
        let wire: WireResponse =
            serde_json::from_slice(&bytes).map_err(|error| ProviderError::MalformedResponse {
                message: Text::from(error.to_string()),
            })?;
        let stop_reason = wire
            .stop_reason
            .as_deref()
            .map_or(StopReason::EndTurn, StopReason::from_wire);
        Ok(CompletionResponse {
            content: wire.content,
            stop_reason,
            usage: Usage {
                input_tokens: wire.usage.input_tokens,
                output_tokens: wire.usage.output_tokens,
            },
        })
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "passed to `Result::map_err`, which supplies the error by value"
)]
fn transport_error(error: reqwest::Error) -> ProviderError {
    ProviderError::Transport {
        message: Text::from(error.to_string()),
    }
}

fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use agnes_message::Text;
    use serde_json::json;

    use crate::{ApiKey, ModelId, Provider, ProviderError, ProviderKind};

    use super::{AnthropicProvider, output_config};

    #[test]
    fn maps_a_schema_to_output_config() {
        let schema = json!({
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "additionalProperties": false
        });
        let Some(config) = output_config(Some(&schema)) else {
            panic!("a schema produces an output config");
        };
        assert_eq!(
            serde_json::to_value(config).unwrap(),
            json!({"format": {"type": "json_schema", "schema": schema}})
        );
        assert!(output_config(None).is_none());
    }

    fn model() -> ModelId {
        ModelId::try_from("claude-opus-5-5").unwrap()
    }

    fn key() -> ApiKey {
        ApiKey::try_from("sk-test").unwrap()
    }

    #[test]
    fn builds_an_api_key_provider() {
        let provider = AnthropicProvider::with_api_key(
            "https://api.anthropic.com",
            model(),
            key(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(provider.kind(), ProviderKind::Anthropic);
        assert_eq!(provider.model().as_str(), "claude-opus-5-5");
    }

    #[test]
    fn builds_a_bearer_provider() {
        let provider = AnthropicProvider::with_bearer_token(
            "https://api.anthropic.com",
            model(),
            key(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(provider.kind(), ProviderKind::Anthropic);
    }

    #[test]
    fn rejects_a_non_http_base_url() {
        let error =
            AnthropicProvider::with_api_key("file:///etc/passwd", model(), key(), Vec::new())
                .unwrap_err();
        assert!(matches!(error, ProviderError::InvalidBaseUrl { .. }));
    }

    #[test]
    fn rejects_an_invalid_header() {
        let error = AnthropicProvider::with_api_key(
            "https://api.anthropic.com",
            model(),
            key(),
            vec![(Text::from("bad header"), Text::from("value"))],
        )
        .unwrap_err();
        assert!(matches!(error, ProviderError::InvalidHeader { .. }));
    }

    #[test]
    fn debug_never_prints_credentials() {
        let provider = AnthropicProvider::with_api_key(
            "https://api.anthropic.com",
            model(),
            ApiKey::try_from("sk-secret").unwrap(),
            vec![(Text::from("x-extra"), Text::from("header-secret"))],
        )
        .unwrap();
        let debug = format!("{provider:?}");
        assert!(!debug.contains("sk-secret"));
        assert!(!debug.contains("header-secret"));
    }
}
