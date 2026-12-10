use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use agnes_message::{ContentBlock, Message, Text, ToolId, ToolName, ToolSpec};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::{self, Stream};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::{
    ApiKey, CompletionRequest, CompletionResponse, CompletionStream, ModelId, Provider,
    ProviderError, ProviderKind, StopReason, StreamEvent, Usage,
};

const ANTHROPIC_VERSION: &str = "2026-10-21";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ERROR_BODY: usize = 8_192;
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

    fn new(
        base_url: &str,
        model: ModelId,
        auth: Auth,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            // A per-read timeout, not a total deadline: streamed responses may
            // run longer than `REQUEST_TIMEOUT` as long as events keep arriving.
            .read_timeout(REQUEST_TIMEOUT)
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
    system: Option<&'a str>,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "is_empty")]
    tools: &'a [ToolSpec],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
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

type ChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>;

struct StreamState {
    chunks: ChunkStream,
    buffer: Vec<u8>,
    pending: VecDeque<StreamEvent>,
    accumulator: StreamAccumulator,
    terminated: bool,
}

/// Streams a response body, decoding server-sent events as they arrive.
fn sse_stream<'a>(response: Response) -> CompletionStream<'a> {
    let chunks: ChunkStream = Box::pin(response.bytes_stream());
    let state = StreamState {
        chunks,
        buffer: Vec::new(),
        pending: VecDeque::new(),
        accumulator: StreamAccumulator::default(),
        terminated: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            // Checked first so an error or a short body never leaks events that
            // were queued before it.
            if state.terminated {
                return None;
            }
            if let Some(event) = state.pending.pop_front() {
                return Some((Ok(event), state));
            }
            if state.accumulator.completed {
                return None;
            }
            match state.chunks.next().await {
                Some(Ok(chunk)) => {
                    state.buffer.extend_from_slice(&chunk);
                    if let Err(error) = state
                        .accumulator
                        .ingest_chunk(&mut state.buffer, &mut state.pending)
                    {
                        state.terminated = true;
                        return Some((Err(error), state));
                    }
                }
                Some(Err(error)) => {
                    state.terminated = true;
                    return Some((Err(transport_error(error)), state));
                }
                None => {
                    state.terminated = true;
                    if state.accumulator.completed {
                        return None;
                    }
                    return Some((
                        Err(ProviderError::Stream {
                            message: Text::from("stream ended before `message_stop`"),
                        }),
                        state,
                    ));
                }
            }
        }
    }))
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

fn normalize_crlf(buffer: &mut Vec<u8>) {
    if !buffer.windows(2).any(|pair| pair == b"\r\n") {
        return;
    }
    let mut read = 0;
    let mut write = 0;
    while read < buffer.len() {
        if buffer[read] == b'\r' && buffer.get(read + 1) == Some(&b'\n') {
            buffer[write] = b'\n';
            read += 2;
        } else {
            buffer[write] = buffer[read];
            read += 1;
        }
        write += 1;
    }
    buffer.truncate(write);
}

fn find_double_newline(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|pair| pair == b"\n\n")
}

fn parse_sse_data(block: &str) -> Option<String> {
    let mut data = String::new();
    for line in block.lines() {
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(value);
    }
    (!data.is_empty()).then_some(data)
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
        let body = WireRequest {
            model: &self.model,
            max_tokens: request.max_tokens,
            system: request.system,
            messages: request.messages.as_slice(),
            tools: request.tools,
            output_config: output_config(request.output_schema),
            stream: None,
        };
        let response = self.post(&body).send().await.map_err(transport_error)?;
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

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let body = WireRequest {
            model: &self.model,
            max_tokens: request.max_tokens,
            system: request.system,
            messages: request.messages.as_slice(),
            tools: request.tools,
            output_config: output_config(request.output_schema),
            stream: Some(true),
        };
        let response = self.post(&body).send().await.map_err(transport_error)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.map_err(transport_error)?;
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body: Text::from(truncate(&body, MAX_ERROR_BODY)),
            });
        }
        Ok(sse_stream(response))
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
    use std::collections::VecDeque;

    use agnes_message::{ContentBlock, Text};
    use serde_json::json;

    use crate::{
        ApiKey, ModelId, Provider, ProviderError, ProviderKind, StopReason, StreamEvent, Usage,
    };

    use super::{AnthropicProvider, StreamAccumulator, output_config};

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
