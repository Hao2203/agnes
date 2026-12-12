use std::collections::VecDeque;
use std::fmt;

use agnes_message::{ContentBlock, Message, Text, ToolId, ToolName, ToolSpec};
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::http::{self, MAX_ERROR_BODY};
use crate::sse::{self, SseAccumulator, find_double_newline, normalize_crlf, parse_sse_data};
use crate::{
    ApiKey, CompletionRequest, CompletionResponse, CompletionStream, ModelId, Provider,
    ProviderCapabilities, ProviderError, ProviderKind, StopReason, StreamEvent, SystemBlock, Usage,
};

const ANTHROPIC_VERSION: &str = "2026-10-21";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const MAX_CONTENT_BLOCKS: usize = 1_024;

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

    /// Replaces the HTTP client used for requests.
    ///
    /// Hosts build one shared client with
    /// [`default_client`](crate::default_client) or their own configuration.
    #[must_use]
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = client;
        self
    }

    fn new(
        base_url: &str,
        model: ModelId,
        auth: Auth,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        let client = http::client()?;
        let endpoint = build_endpoint(base_url)?;
        let headers = http::parse_headers(headers)?;
        Ok(Self {
            client,
            endpoint,
            model,
            auth,
            headers,
        })
    }

    fn post(&self, body: &WireRequest<'_>) -> RequestBuilder {
        let mut builder = self
            .client
            .post(self.endpoint.clone())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(body);
        for (name, value) in &self.headers {
            builder = builder.header(name.clone(), value.clone());
        }
        match &self.auth {
            Auth::ApiKey(key) => builder.header("x-api-key", key.expose_secret()),
            Auth::Bearer(token) => builder
                .header("authorization", format!("Bearer {}", token.expose_secret()))
                .header("anthropic-beta", OAUTH_BETA),
        }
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
    system: Option<&'a [WireSystemBlock<'a>]>,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "is_empty")]
    tools: &'a [ToolSpec],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

#[derive(Serialize)]
struct WireSystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

fn wire_system<'a>(blocks: &'a [SystemBlock<'a>]) -> Vec<WireSystemBlock<'a>> {
    blocks
        .iter()
        .map(|block| WireSystemBlock {
            kind: "text",
            text: block.text,
            cache_control: block.cache.then_some(CacheControl { kind: "ephemeral" }),
        })
        .collect()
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

/// A content block while its deltas are still arriving.
#[derive(Debug)]
enum PartialBlock {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: String,
    },
    Raw(Value),
}

/// Assembles streamed Anthropic events into a [`CompletionResponse`].
#[derive(Debug)]
struct StreamAccumulator {
    content: Vec<Option<PartialBlock>>,
    stop_reason: StopReason,
    usage: Usage,
    completed: bool,
}

impl Default for StreamAccumulator {
    fn default() -> Self {
        Self {
            content: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
            completed: false,
        }
    }
}

impl StreamAccumulator {
    fn ingest_chunk(
        &mut self,
        buffer: &mut Vec<u8>,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError> {
        normalize_crlf(buffer);
        while let Some(end) = find_double_newline(buffer) {
            let block: Vec<u8> = buffer.drain(..end + 2).collect();
            let text = std::str::from_utf8(&block[..end])
                .map_err(|error| malformed(format!("stream is not valid UTF-8: {error}")))?;
            let Some(data) = parse_sse_data(text) else {
                continue;
            };
            let payload: Value = serde_json::from_str(&data)
                .map_err(|error| malformed(format!("could not decode stream event: {error}")))?;
            self.ingest(&payload, pending)?;
        }
        Ok(())
    }

    fn ingest(
        &mut self,
        payload: &Value,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError> {
        if self.completed {
            return Ok(());
        }
        match payload.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = payload.pointer("/message/usage") {
                    self.usage.input_tokens = token_count(usage.get("input_tokens"));
                    self.usage.output_tokens = token_count(usage.get("output_tokens"));
                }
                pending.push_back(StreamEvent::Progress);
            }
            Some("content_block_start") => {
                self.start_block(payload, pending)?;
                pending.push_back(StreamEvent::Progress);
            }
            Some("content_block_delta") => self.apply_delta(payload, pending)?,
            Some("message_delta") => {
                if let Some(reason) = payload
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                {
                    self.stop_reason = StopReason::from_wire(reason);
                }
                if let Some(output) = payload.pointer("/usage/output_tokens") {
                    self.usage.output_tokens = token_count(Some(output));
                }
                pending.push_back(StreamEvent::Progress);
            }
            Some("message_stop") => {
                pending.push_back(StreamEvent::Finished(self.finish()?));
                self.completed = true;
            }
            Some("error") => {
                let message = payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the provider reported a stream error");
                return Err(ProviderError::Stream {
                    message: Text::from(message),
                });
            }
            // Keep-alives and any other event mean the connection is still
            // alive, so they reset the consumer's stall timer.
            _ => pending.push_back(StreamEvent::Progress),
        }
        Ok(())
    }

    fn start_block(
        &mut self,
        payload: &Value,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let index = event_index(payload)?;
        let block = payload.get("content_block").cloned().unwrap_or(Value::Null);
        let partial = match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !text.is_empty() {
                    pending.push_back(StreamEvent::Delta(Text::from(text.clone())));
                }
                PartialBlock::Text(text)
            }
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| malformed("tool_use block is missing an `id`"))?
                    .to_owned();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| malformed("tool_use block is missing a `name`"))?
                    .to_owned();
                PartialBlock::ToolUse {
                    id,
                    name,
                    input: String::new(),
                }
            }
            _ => PartialBlock::Raw(block),
        };
        self.set_block(index, partial)?;
        Ok(())
    }

    fn apply_delta(
        &mut self,
        payload: &Value,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let index = event_index(payload)?;
        let Some(delta) = payload.get("delta") else {
            return Ok(());
        };
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    pending.push_back(StreamEvent::Delta(Text::from(text)));
                }
                if let Some(PartialBlock::Text(buffer)) = self.block_mut(index) {
                    buffer.push_str(text);
                }
            }
            Some("input_json_delta") => {
                let fragment = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(PartialBlock::ToolUse { input, .. }) = self.block_mut(index) {
                    input.push_str(fragment);
                }
                pending.push_back(StreamEvent::Progress);
            }
            _ => pending.push_back(StreamEvent::Progress),
        }
        Ok(())
    }

    fn set_block(&mut self, index: usize, block: PartialBlock) -> Result<(), ProviderError> {
        if index >= MAX_CONTENT_BLOCKS {
            return Err(malformed(format!(
                "content block index {index} exceeds the supported {MAX_CONTENT_BLOCKS}"
            )));
        }
        if self.content.len() <= index {
            self.content.resize_with(index + 1, || None);
        }
        self.content[index] = Some(block);
        Ok(())
    }

    fn block_mut(&mut self, index: usize) -> Option<&mut PartialBlock> {
        self.content.get_mut(index).and_then(Option::as_mut)
    }

    fn finish(&mut self) -> Result<CompletionResponse, ProviderError> {
        let partials = std::mem::take(&mut self.content);
        let mut content = Vec::with_capacity(partials.len());
        for partial in partials.into_iter().flatten() {
            match partial {
                PartialBlock::Text(text) => content.push(ContentBlock::Text {
                    text: Text::from(text),
                }),
                PartialBlock::ToolUse { id, name, input } => {
                    let input = if input.trim().is_empty() {
                        Value::Object(serde_json::Map::default())
                    } else {
                        serde_json::from_str(&input).map_err(|error| {
                            malformed(format!("tool input is not valid JSON: {error}"))
                        })?
                    };
                    content.push(ContentBlock::ToolUse {
                        id: ToolId::try_from(id.as_str()).map_err(|error| {
                            malformed(format!("invalid tool id in stream: {error}"))
                        })?,
                        name: ToolName::try_from(name.as_str()).map_err(|error| {
                            malformed(format!("invalid tool name in stream: {error}"))
                        })?,
                        input,
                    });
                }
                PartialBlock::Raw(value) => content.push(ContentBlock::Raw(value)),
            }
        }
        Ok(CompletionResponse {
            content,
            stop_reason: self.stop_reason.clone(),
            usage: self.usage,
        })
    }
}

impl SseAccumulator for StreamAccumulator {
    fn ingest_chunk(
        &mut self,
        buffer: &mut Vec<u8>,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError> {
        Self::ingest_chunk(self, buffer, pending)
    }

    fn completed(&self) -> bool {
        self.completed
    }

    fn terminator(&self) -> &'static str {
        "`message_stop`"
    }
}

fn event_index(payload: &Value) -> Result<usize, ProviderError> {
    payload
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| malformed("stream event is missing a valid `index`"))
}

fn token_count(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX))
}

fn malformed(message: impl Into<String>) -> ProviderError {
    ProviderError::MalformedResponse {
        message: Text::from(message.into()),
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let system = wire_system(request.system);
        let body = WireRequest {
            model: request.model.unwrap_or(&self.model),
            max_tokens: request.max_tokens,
            system: (!system.is_empty()).then_some(system.as_slice()),
            messages: request.messages.as_slice(),
            tools: request.tools,
            output_config: output_config(request.output_schema),
            stream: None,
        };
        let response = self
            .post(&body)
            .send()
            .await
            .map_err(http::transport_error)?;
        let status = response.status();
        let retry_after = http::retry_after(response.headers());
        if !status.is_success() {
            let body = response.text().await.map_err(http::transport_error)?;
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body: Text::from(http::truncate(&body, MAX_ERROR_BODY)),
                retry_after,
            });
        }

        let bytes = response.bytes().await.map_err(http::transport_error)?;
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

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let system = wire_system(request.system);
        let body = WireRequest {
            model: request.model.unwrap_or(&self.model),
            max_tokens: request.max_tokens,
            system: (!system.is_empty()).then_some(system.as_slice()),
            messages: request.messages.as_slice(),
            tools: request.tools,
            output_config: output_config(request.output_schema),
            stream: Some(true),
        };
        let response = self
            .post(&body)
            .send()
            .await
            .map_err(http::transport_error)?;
        let status = response.status();
        let retry_after = http::retry_after(response.headers());
        if !status.is_success() {
            let body = response.text().await.map_err(http::transport_error)?;
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body: Text::from(http::truncate(&body, MAX_ERROR_BODY)),
                retry_after,
            });
        }
        Ok(sse::sse_stream(response, StreamAccumulator::default()))
    }

    fn model(&self) -> &ModelId {
        &self.model
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            prompt_caching: true,
            system_blocks: true,
            structured_output: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use agnes_message::{ContentBlock, Text};
    use serde_json::json;

    use crate::{
        ApiKey, ModelId, Provider, ProviderError, ProviderKind, StopReason, StreamEvent,
        SystemBlock, Usage,
    };

    use super::{AnthropicProvider, StreamAccumulator, output_config, wire_system};

    /// Feeds `chunks` through the decoder and collects the emitted events.
    fn drive(
        accumulator: &mut StreamAccumulator,
        chunks: &[&[u8]],
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        let mut buffer = Vec::new();
        let mut pending = VecDeque::new();
        for chunk in chunks {
            buffer.extend_from_slice(chunk);
            accumulator.ingest_chunk(&mut buffer, &mut pending)?;
        }
        Ok(pending.into_iter().collect())
    }

    fn chunked(sse: &str, size: usize) -> Vec<&[u8]> {
        sse.as_bytes().chunks(size).collect()
    }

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

    #[test]
    fn serializes_system_blocks_with_optional_cache_control() {
        let blocks = [
            SystemBlock::new("plain"),
            SystemBlock::cached("long and reusable"),
        ];
        assert_eq!(
            serde_json::to_value(wire_system(&blocks)).unwrap(),
            json!([
                {"type": "text", "text": "plain"},
                {
                    "type": "text",
                    "text": "long and reusable",
                    "cache_control": {"type": "ephemeral"}
                }
            ])
        );
        assert_eq!(serde_json::to_value(wire_system(&[])).unwrap(), json!([]));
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

    #[test]
    fn assembles_a_streamed_text_response() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" world\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let mut accumulator = StreamAccumulator::default();

        // Split mid-event so the decoder has to buffer partial blocks.
        let events = drive(&mut accumulator, &chunked(sse, 17)).unwrap();

        assert_eq!(
            events,
            vec![
                StreamEvent::Progress,
                StreamEvent::Progress,
                StreamEvent::Delta(Text::from("Hello")),
                StreamEvent::Delta(Text::from(" world")),
                StreamEvent::Progress,
                StreamEvent::Progress,
                StreamEvent::Finished(crate::CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: Text::from("Hello world"),
                    }],
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: 25,
                        output_tokens: 3,
                    },
                }),
            ]
        );
    }

    #[test]
    fn assembles_a_streamed_tool_call() {
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":8,\"output_tokens\":1}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"weather\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Paris\\\"}\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let mut accumulator = StreamAccumulator::default();

        let events = drive(&mut accumulator, &chunked(sse, 11)).unwrap();
        let Some(StreamEvent::Finished(response)) = events.last() else {
            panic!("the stream should end with a response: {events:?}");
        };
        assert_eq!(response.stop_reason, StopReason::ToolUse);
        assert_eq!(response.usage.input_tokens, 8);
        assert_eq!(response.usage.output_tokens, 9);
        assert_eq!(
            response.content,
            vec![ContentBlock::ToolUse {
                id: "toolu_1".try_into().unwrap(),
                name: "weather".try_into().unwrap(),
                input: json!({"city": "Paris"}),
            }]
        );
    }

    #[test]
    fn supports_crlf_line_endings() {
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\r\n\r\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\r\n\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\n\r\n",
            "data: {\"type\":\"message_stop\"}\r\n\r\n",
        );
        let mut accumulator = StreamAccumulator::default();

        let events = drive(&mut accumulator, &chunked(sse, 9)).unwrap();
        assert!(matches!(events.last(), Some(StreamEvent::Finished(_))));
    }

    #[test]
    fn reports_a_streamed_error_event() {
        let sse = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n";
        let mut accumulator = StreamAccumulator::default();

        let error = drive(&mut accumulator, &chunked(sse, 5)).unwrap_err();
        match error {
            ProviderError::Stream { message } => {
                assert_eq!(message.as_str(), "overloaded");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rejects_an_out_of_range_content_block_index() {
        let sse = "data: {\"type\":\"content_block_start\",\"index\":1024,\"content_block\":{\"type\":\"text\"}}\n\n";
        let mut accumulator = StreamAccumulator::default();

        let error = drive(&mut accumulator, &chunked(sse, 7)).unwrap_err();
        match error {
            ProviderError::MalformedResponse { message } => {
                assert!(message.as_str().contains("content block index"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn ignores_events_after_message_stop() {
        let sse = concat!(
            "data: {\"type\":\"message_stop\"}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let mut accumulator = StreamAccumulator::default();

        let events = drive(&mut accumulator, &chunked(sse, 13)).unwrap();
        let finished = events
            .iter()
            .filter(|event| matches!(event, StreamEvent::Finished(_)))
            .count();
        assert_eq!(finished, 1);
    }

    #[test]
    fn reports_unknown_events_as_progress() {
        let sse = concat!(
            "data: {\"type\":\"ping\"}\n\n",
            "data: {\"type\":\"future_event\",\"value\":1}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let mut accumulator = StreamAccumulator::default();

        let events = drive(&mut accumulator, &[sse.as_bytes()]).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], StreamEvent::Progress);
        assert_eq!(events[1], StreamEvent::Progress);
        assert!(matches!(events[2], StreamEvent::Finished(_)));
    }
}

#[cfg(test)]
mod k1_tests {
    use crate::{ApiKey, ModelId, Provider, ProviderKind};

    use super::AnthropicProvider;

    #[test]
    fn accepts_a_shared_http_client() {
        let provider = AnthropicProvider::with_api_key(
            "https://api.example.test",
            ModelId::try_from("test-model").unwrap(),
            ApiKey::try_from("test-key").unwrap(),
            Vec::new(),
        )
        .unwrap()
        .with_client(crate::http::default_client().unwrap());
        assert_eq!(provider.model().as_str(), "test-model");
        assert_eq!(provider.kind(), ProviderKind::Anthropic);
    }
}
