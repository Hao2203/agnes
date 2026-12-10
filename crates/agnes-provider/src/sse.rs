//! Shared server-sent-events decoding for the HTTP backends.

use std::collections::VecDeque;
use std::pin::Pin;

use agnes_message::Text;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::{self, Stream};
use reqwest::Response;

use crate::{CompletionStream, ProviderError, StreamEvent};

/// What a backend-specific decoder must provide to be driven by [`sse_stream`].
pub(crate) trait SseAccumulator: Send {
    /// Consumes complete events from `buffer`, queueing results in `pending`.
    fn ingest_chunk(
        &mut self,
        buffer: &mut Vec<u8>,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), ProviderError>;

    /// Returns `true` once the final response event has been queued.
    fn completed(&self) -> bool;

    /// Describes the terminator the backend expects, for the truncated-stream
    /// error message.
    fn terminator(&self) -> &'static str;
}

type ChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>;

struct StreamState<A> {
    chunks: ChunkStream,
    buffer: Vec<u8>,
    pending: VecDeque<StreamEvent>,
    accumulator: A,
    terminated: bool,
}

/// Streams a response body, decoding server-sent events as they arrive.
pub(crate) fn sse_stream<'a, A>(response: Response, accumulator: A) -> CompletionStream<'a>
where
    A: SseAccumulator + 'a,
{
    let chunks: ChunkStream = Box::pin(response.bytes_stream());
    let state = StreamState {
        chunks,
        buffer: Vec::new(),
        pending: VecDeque::new(),
        accumulator,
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
            if state.accumulator.completed() {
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
                    return Some((
                        Err(ProviderError::Transport {
                            message: Text::from(error.to_string()),
                        }),
                        state,
                    ));
                }
                None => {
                    state.terminated = true;
                    if state.accumulator.completed() {
                        return None;
                    }
                    return Some((
                        Err(ProviderError::Stream {
                            message: Text::from(format!(
                                "stream ended before {}",
                                state.accumulator.terminator()
                            )),
                        }),
                        state,
                    ));
                }
            }
        }
    }))
}

/// Rewrites CRLF line endings in place so event parsing only sees `\n`.
pub(crate) fn normalize_crlf(buffer: &mut Vec<u8>) {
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

/// Finds the end of the next complete SSE event.
pub(crate) fn find_double_newline(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|pair| pair == b"\n\n")
}

/// Joins the `data:` lines of one event, or `None` when it carries no data.
pub(crate) fn parse_sse_data(block: &str) -> Option<String> {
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
