use std::time::Duration;

use agnes_message::{ContentBlock, Message, Text, ToolSpec};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::Auth;
use crate::{
    CompletionRequest, CompletionResponse, ModelId, Provider, ProviderError, ProviderKind,
    StopReason, Usage,
};

const ANTHROPIC_VERSION: &str = "2026-10-21";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ERROR_BODY: usize = 8_192;

/// The Anthropic Messages API backend.
pub(crate) struct AnthropicProvider {
    client: Client,
    endpoint: Url,
    model: ModelId,
    auth: Auth,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl AnthropicProvider {
    pub(crate) fn new(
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
            messages: request.messages,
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
            Auth::ApiKey(key) => builder.header("x-api-key", key.as_str()),
            Auth::Bearer(token) => builder
                .header("authorization", format!("Bearer {}", token.as_str()))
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
            .map(StopReason::from_wire)
            .unwrap_or(StopReason::EndTurn);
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
    use serde_json::json;

    use super::output_config;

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
}
