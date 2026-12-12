//! The OpenAI-compatible Chat Completions backend.
//!
//! This targets the `POST {base_url}/chat/completions` shape that most
//! OpenAI-compatible servers expose. Provider-specific blocks in the history
//! (`ContentBlock::Raw`, such as reasoning summaries) are not replayed, and
//! prompt caching is left to the server: OpenAI-compatible APIs cache
//! automatically and expose no request-side control.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use agnes_message::{ContentBlock, Message, Role, Text, ToolId, ToolName, ToolSpec};
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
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

/// Largest number of streamed tool calls accepted for one response.
const MAX_TOOL_CALLS: usize = 256;

/// The OpenAI-compatible Chat Completions backend.
pub struct OpenAiProvider {
    client: Client,
    endpoint: Url,
    model: ModelId,
    key: Option<ApiKey>,
    headers: Vec<(HeaderName, HeaderValue)>,
    structured_output: bool,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiProvider")
            .field("endpoint", &self.endpoint.host_str())
            .field("model", &self.model)
            .field("structured_output", &self.structured_output)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// Builds a provider that authenticates with `Authorization: Bearer`.
    ///
    /// `base_url` is the API root, such as `https://api.openai.com/v1`.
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
        Self::new(base_url, model, Some(key), headers)
    }

    /// Builds a provider that sends no `Authorization` header.
    ///
    /// This suits local servers that do not check credentials.
    ///
    /// # Errors
    ///
    /// Same as [`OpenAiProvider::with_api_key`].
    pub fn without_auth(
        base_url: &str,
        model: ModelId,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        Self::new(base_url, model, None, headers)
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
        key: Option<ApiKey>,
        headers: Vec<(Text, Text)>,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            client: http::client()?,
            endpoint: build_endpoint(base_url)?,
            model,
            key,
            headers: http::parse_headers(headers)?,
            structured_output: true,
        })
    }

    /// Declares that the server rejects `response_format.json_schema`.
    ///
    /// The provider then silently ignores [`CompletionRequest::output_schema`].
    /// Use this for compatible servers that only implement the base Chat
    /// Completions shape.
    #[must_use]
    pub fn without_structured_output(mut self) -> Self {
        self.structured_output = false;
        self
    }

    fn post(&self, body: &WireRequest<'_>) -> RequestBuilder {
        let mut builder = self.client.post(self.endpoint.clone()).json(body);
        for (name, value) in &self.headers {
            builder = builder.header(name.clone(), value.clone());
        }
        if let Some(key) = &self.key {
            builder = builder.header(AUTHORIZATION, format!("Bearer {}", key.expose_secret()));
        }
        builder
    }
}

fn build_endpoint(base_url: &str) -> Result<Url, ProviderError> {
    let trimmed = base_url.trim_end_matches('/');
    let candidate = if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    };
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
    messages: &'a [WireMessage<'a>],
    max_tokens: u32,
    #[serde(skip_serializing_if = "is_empty")]
    tools: &'a [WireTool<'a>],
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<WireResponseFormat<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<WireStreamOptions>,
}

#[derive(Debug, Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireToolCall<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunctionCall<'a>,
}

#[derive(Debug, Serialize)]
struct WireFunctionCall<'a> {
    name: &'a str,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireToolFunction<'a>,
}

#[derive(Debug, Serialize)]
struct WireToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Debug, Serialize)]
struct WireResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    json_schema: WireJsonSchema<'a>,
}

#[derive(Debug, Serialize)]
struct WireJsonSchema<'a> {
    name: &'static str,
    schema: &'a Value,
    strict: bool,
}

#[derive(Debug, Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

fn wire_messages<'a>(system: &[SystemBlock<'_>], messages: &'a [Message]) -> Vec<WireMessage<'a>> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    let system_text = system
        .iter()
        .map(|block| block.text)
        .collect::<Vec<_>>()
        .join("\n\n");
    if !system_text.is_empty() {
        out.push(WireMessage {
            role: "system",
            content: Some(system_text),
            tool_calls: None,
            tool_call_id: None,
        });
    }
    for message in messages {
        match message.role {
            Role::Assistant => {
                if let Some(wire) = assistant_message(message) {
                    out.push(wire);
                }
            }
            Role::User => user_messages(message, &mut out),
        }
    }
    out
}

fn assistant_message(message: &Message) -> Option<WireMessage<'_>> {
    let mut texts = Vec::new();
    let mut calls = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => texts.push(text.as_str()),
            ContentBlock::ToolUse { id, name, input } => calls.push(WireToolCall {
                id: id.as_str(),
                kind: "function",
                function: WireFunctionCall {
                    name: name.as_str(),
                    arguments: input.to_string(),
                },
            }),
            ContentBlock::ToolResult { .. } | ContentBlock::Raw(_) => {}
        }
    }
    if texts.is_empty() && calls.is_empty() {
        return None;
    }
    Some(WireMessage {
        role: "assistant",
        content: (!texts.is_empty()).then(|| texts.join("\n\n")),
        tool_calls: (!calls.is_empty()).then_some(calls),
        tool_call_id: None,
    })
}

fn user_messages<'a>(message: &'a Message, out: &mut Vec<WireMessage<'a>>) {
    let mut texts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => out.push(WireMessage {
                role: "tool",
                content: Some(content.to_string()),
                tool_calls: None,
                tool_call_id: Some(tool_use_id.as_str()),
            }),
            ContentBlock::Text { text } => texts.push(text.as_str()),
            ContentBlock::ToolUse { .. } | ContentBlock::Raw(_) => {}
        }
    }
    if !texts.is_empty() {
        out.push(WireMessage {
            role: "user",
            content: Some(texts.join("\n\n")),
            tool_calls: None,
            tool_call_id: None,
        });
    }
}

fn wire_tools(tools: &[ToolSpec]) -> Vec<WireTool<'_>> {
    tools
        .iter()
        .map(|tool| WireTool {
            kind: "function",
            function: WireToolFunction {
                name: tool.name.as_str(),
                description: tool.description.as_str(),
                parameters: &tool.input_schema,
            },
        })
        .collect()
}

fn wire_response_format(schema: &Value) -> WireResponseFormat<'_> {
    WireResponseFormat {
        kind: "json_schema",
        json_schema: WireJsonSchema {
            name: "output",
            schema,
            strict: false,
        },
    }
}

fn is_empty<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

#[derive(Debug, Deserialize)]
struct WireResponse {
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    message: WireAssistantMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireAssistantMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<WireResponseToolCall>,
}

#[derive(Debug, Deserialize)]
struct WireResponseToolCall {
    id: String,
    function: WireResponseFunction,
}

#[derive(Debug, Deserialize)]
struct WireResponseFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

fn usage(wire: WireUsage) -> Usage {
    Usage {
        input_tokens: wire.prompt_tokens,
        output_tokens: wire.completion_tokens,
    }
}

fn stop_reason(value: Option<&str>) -> StopReason {
    match value {
        None | Some("stop" | "end_turn") => StopReason::EndTurn,
        Some("length" | "max_tokens") => StopReason::MaxTokens,
        Some("tool_calls" | "function_call") => StopReason::ToolUse,
        Some("content_filter" | "refusal") => StopReason::Refusal,
        Some(other) => StopReason::Other(Text::from(other)),
    }
}

fn parse_arguments(raw: &str) -> Result<Value, ProviderError> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(raw)
        .map_err(|error| malformed(format!("tool arguments are not valid JSON: {error}")))
}

fn tool_use(wire: &WireResponseToolCall) -> Result<ContentBlock, ProviderError> {
    Ok(ContentBlock::ToolUse {
        id: ToolId::try_from(wire.id.as_str())
            .map_err(|error| malformed(format!("invalid tool id in response: {error}")))?,
        name: ToolName::try_from(wire.function.name.as_str())
            .map_err(|error| malformed(format!("invalid tool name in response: {error}")))?,
        input: parse_arguments(&wire.function.arguments)?,
    })
}

fn malformed(message: impl Into<String>) -> ProviderError {
    ProviderError::MalformedResponse {
        message: Text::from(message.into()),
    }
}

/// A tool call while its argument deltas are still arriving.
#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Assembles streamed Chat Completions chunks into a [`CompletionResponse`].
#[derive(Debug, Default)]
struct StreamAccumulator {
    text: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<String>,
    usage: Usage,
    completed: bool,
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
            if data.trim() == "[DONE]" {
                if !self.completed {
                    pending.push_back(StreamEvent::Finished(self.finish()?));
                    self.completed = true;
                }
                continue;
            }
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
        if let Some(error) = payload.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the provider reported a stream error");
            return Err(ProviderError::Stream {
                message: Text::from(message),
            });
        }
        if let Some(wire) = payload.get("usage").filter(|value| !value.is_null()) {
            self.usage = usage(WireUsage {
                prompt_tokens: token_count(wire.get("prompt_tokens")),
                completion_tokens: token_count(wire.get("completion_tokens")),
            });
        }
        let Some(choice) = payload
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            pending.push_back(StreamEvent::Progress);
            return Ok(());
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            pending.push_back(StreamEvent::Progress);
            return Ok(());
        };
        let mut progressed = false;
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            self.text.push_str(text);
            pending.push_back(StreamEvent::Delta(Text::from(text)));
            progressed = true;
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                self.apply_tool_delta(call)?;
                progressed = true;
            }
        }
        if !progressed {
            pending.push_back(StreamEvent::Progress);
        }
        Ok(())
    }

    fn apply_tool_delta(&mut self, delta: &Value) -> Result<(), ProviderError> {
        let index = delta
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| malformed("tool call delta is missing a valid `index`"))?;
        if index >= MAX_TOOL_CALLS {
            return Err(malformed(format!(
                "tool call index {index} exceeds the supported {MAX_TOOL_CALLS}"
            )));
        }
        let call = self.tool_calls.entry(index).or_default();
        if let Some(id) = delta.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            id.clone_into(&mut call.id);
        }
        if let Some(function) = delta.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str)
                && !name.is_empty()
            {
                name.clone_into(&mut call.name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                call.arguments.push_str(arguments);
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<CompletionResponse, ProviderError> {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(ContentBlock::Text {
                text: Text::from(self.text.clone()),
            });
        }
        let calls = std::mem::take(&mut self.tool_calls);
        let has_tool_use = !calls.is_empty();
        for (_, call) in calls {
            if call.id.is_empty() {
                return Err(malformed("streamed tool call is missing an `id`"));
            }
            if call.name.is_empty() {
                return Err(malformed("streamed tool call is missing a `name`"));
            }
            content.push(tool_use(&WireResponseToolCall {
                id: call.id,
                function: WireResponseFunction {
                    name: call.name,
                    arguments: call.arguments,
                },
            })?);
        }
        let stop_reason = match self.finish_reason.as_deref() {
            Some(reason) => stop_reason(Some(reason)),
            None if has_tool_use => StopReason::ToolUse,
            None => StopReason::EndTurn,
        };
        Ok(CompletionResponse {
            content,
            stop_reason,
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
        "`[DONE]`"
    }
}

fn token_count(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX))
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let messages = wire_messages(request.system, request.messages.as_slice());
        let tools = wire_tools(request.tools);
        let body = WireRequest {
            model: request.model.unwrap_or(&self.model),
            messages: &messages,
            max_tokens: request.max_tokens,
            tools: &tools,
            response_format: self
                .structured_output
                .then_some(request.output_schema)
                .flatten()
                .map(wire_response_format),
            stream: None,
            stream_options: None,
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
            serde_json::from_slice(&bytes).map_err(|error| malformed(error.to_string()))?;
        let choice = wire
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| malformed("response has no choices"))?;
        let mut content = Vec::new();
        if let Some(text) = choice.message.content.filter(|text| !text.is_empty()) {
            content.push(ContentBlock::Text {
                text: Text::from(text),
            });
        }
        for call in &choice.message.tool_calls {
            content.push(tool_use(call)?);
        }
        Ok(CompletionResponse {
            content,
            stop_reason: stop_reason(choice.finish_reason.as_deref()),
            usage: wire.usage.map_or_else(Usage::default, usage),
        })
    }

    async fn complete_stream<'a>(
        &'a self,
        request: CompletionRequest<'a>,
    ) -> Result<CompletionStream<'a>, ProviderError> {
        let messages = wire_messages(request.system, request.messages.as_slice());
        let tools = wire_tools(request.tools);
        let body = WireRequest {
            model: request.model.unwrap_or(&self.model),
            messages: &messages,
            max_tokens: request.max_tokens,
            tools: &tools,
            response_format: self
                .structured_output
                .then_some(request.output_schema)
                .flatten()
                .map(wire_response_format),
            stream: Some(true),
            stream_options: Some(WireStreamOptions {
                include_usage: true,
            }),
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
        ProviderKind::OpenAi
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            prompt_caching: false,
            system_blocks: false,
            structured_output: self.structured_output,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use agnes_message::{ContentBlock, Message, Role, Text, ToolId, ToolName, ToolSpec};
    use serde_json::json;

    use crate::{ModelId, Provider, ProviderKind, StopReason, StreamEvent, SystemBlock};

    use super::{
        OpenAiProvider, StreamAccumulator, build_endpoint, stop_reason, wire_messages, wire_tools,
    };

    fn model() -> ModelId {
        ModelId::try_from("gpt-test").unwrap()
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    #[test]
    fn appends_the_chat_completions_path_once() {
        assert_eq!(
            build_endpoint("https://api.openai.com/v1")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            build_endpoint("https://example.test/v1/chat/completions/")
                .unwrap()
                .as_str(),
            "https://example.test/v1/chat/completions"
        );
        assert!(build_endpoint("ftp://example.test/v1").is_err());
    }

    #[test]
    fn joins_system_blocks_and_user_text() {
        let system = [SystemBlock::cached("first"), SystemBlock::new("second")];
        let history = [user("hello")];
        let messages = wire_messages(&system, &history);
        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            json!([
                {"role": "system", "content": "first\n\nsecond"},
                {"role": "user", "content": "hello"}
            ])
        );
    }

    #[test]
    fn renders_tool_results_as_tool_messages() {
        let call = ContentBlock::ToolUse {
            id: ToolId::try_from("call_1").unwrap(),
            name: ToolName::try_from("Read").unwrap(),
            input: json!({"path": "a.txt"}),
        };
        let result = ContentBlock::ToolResult {
            tool_use_id: ToolId::try_from("call_1").unwrap(),
            content: Text::from("file body"),
            is_error: false,
        };
        let history = [
            Message {
                role: Role::Assistant,
                content: vec![call],
            },
            Message {
                role: Role::User,
                content: vec![result],
            },
        ];
        let messages = wire_messages(&[], &history);
        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            json!([
                {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "Read", "arguments": "{\"path\":\"a.txt\"}"}
                    }]
                },
                {"role": "tool", "content": "file body", "tool_call_id": "call_1"}
            ])
        );
    }

    #[test]
    fn wraps_tools_as_functions() {
        let tools = [ToolSpec {
            name: ToolName::try_from("Read").unwrap(),
            description: Text::from("read a file"),
            input_schema: json!({"type": "object"}),
        }];
        assert_eq!(
            serde_json::to_value(wire_tools(&tools)).unwrap(),
            json!([{
                "type": "function",
                "function": {
                    "name": "Read",
                    "description": "read a file",
                    "parameters": {"type": "object"}
                }
            }])
        );
    }

    #[test]
    fn maps_stop_reasons() {
        assert_eq!(stop_reason(Some("stop")), StopReason::EndTurn);
        assert_eq!(stop_reason(None), StopReason::EndTurn);
        assert_eq!(stop_reason(Some("length")), StopReason::MaxTokens);
        assert_eq!(stop_reason(Some("tool_calls")), StopReason::ToolUse);
        assert_eq!(stop_reason(Some("content_filter")), StopReason::Refusal);
    }

    #[test]
    fn assembles_streamed_text_and_tool_calls() {
        let sse = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"a.txt\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
            "data: [DONE]\n\n",
        );
        let mut accumulator = StreamAccumulator::default();
        let mut buffer = Vec::new();
        let mut pending = VecDeque::new();
        for chunk in sse.as_bytes().chunks(17) {
            buffer.extend_from_slice(chunk);
            accumulator.ingest_chunk(&mut buffer, &mut pending).unwrap();
        }

        let deltas: Vec<Text> = pending
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Delta(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, [Text::from("Hi")]);

        let Some(StreamEvent::Finished(response)) = pending.back() else {
            panic!("the stream ends with the finished response");
        };
        assert_eq!(response.stop_reason, StopReason::ToolUse);
        assert_eq!(response.usage.input_tokens, 10);
        assert_eq!(response.usage.output_tokens, 5);
        assert_eq!(response.content.len(), 2);
        assert!(
            matches!(&response.content[0], ContentBlock::Text { text } if text.as_str() == "Hi")
        );
        assert!(matches!(
            &response.content[1],
            ContentBlock::ToolUse { id, name, input }
                if id.as_str() == "call_1"
                    && name.as_str() == "Read"
                    && input == &json!({"path": "a.txt"})
        ));
    }

    #[test]
    fn reports_stream_errors() {
        let sse = "data: {\"error\":{\"message\":\"overloaded\"}}\n\n";
        let mut accumulator = StreamAccumulator::default();
        let mut buffer = sse.as_bytes().to_vec();
        let mut pending = VecDeque::new();
        let error = accumulator
            .ingest_chunk(&mut buffer, &mut pending)
            .unwrap_err();
        assert!(error.to_string().contains("overloaded"));
    }

    #[test]
    fn exposes_capabilities() {
        let provider =
            OpenAiProvider::without_auth("https://example.test/v1", model(), Vec::new()).unwrap();
        assert_eq!(provider.kind(), ProviderKind::OpenAi);
        assert!(provider.capabilities().streaming);
        assert!(provider.capabilities().structured_output);
        assert!(!provider.capabilities().prompt_caching);

        let plain = OpenAiProvider::without_auth("https://example.test/v1", model(), Vec::new())
            .unwrap()
            .without_structured_output();
        assert!(!plain.capabilities().structured_output);
    }
}

#[cfg(test)]
mod k1_tests {
    use crate::{ApiKey, ModelId, Provider, ProviderKind};

    use super::OpenAiProvider;

    #[test]
    fn accepts_a_shared_http_client() {
        let provider = OpenAiProvider::with_api_key(
            "https://api.example.test/v1",
            ModelId::try_from("test-model").unwrap(),
            ApiKey::try_from("test-key").unwrap(),
            Vec::new(),
        )
        .unwrap()
        .with_client(crate::http::default_client().unwrap());
        assert_eq!(provider.model().as_str(), "test-model");
        assert_eq!(provider.kind(), ProviderKind::OpenAi);
    }
}
