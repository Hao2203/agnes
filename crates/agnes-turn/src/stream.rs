//! Turn streams: the public item contract and the adapter that drives the
//! async turn engine only while the consumer polls.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use agnes_message::Prompt;
use agnes_runtime::RequestContext;
use futures_util::{Stream, StreamExt};
use tokio::sync::mpsc;

use crate::clock::ActiveClock;
use crate::{AgentEvent, TurnError, TurnResult, TurnSession, Usage};

/// One item in a turn's event stream.
///
/// A successful turn ends with exactly one [`TurnStreamEvent::Finished`]; a
/// fatal failure ends with one `Err(TurnError)` item and no `Finished`.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnStreamEvent {
    /// A progress event produced during the turn.
    Event(AgentEvent),
    /// The terminal outcome of a successful turn.
    Finished(TurnResult),
}

/// A turn's event stream.
pub type TurnStream<'a> =
    Pin<Box<dyn Stream<Item = Result<TurnStreamEvent, TurnError>> + Send + 'a>>;

/// Drives a turn stream to its terminal item, forwarding every progress event.
///
/// A successful turn resolves with its [`TurnResult`]. A fatal failure resolves
/// with the stream's terminal [`TurnError`], and a stream that ends without a
/// terminal item resolves with [`TurnError::Incomplete`].
///
/// Cancellation stays host-owned: to cancel, call
/// [`Cancellation::cancel`](agnes_runtime::Cancellation::cancel) and keep
/// driving the stream to its terminal item so the session rolls back before
/// reuse. The driver may be dropped and recreated between polls; the stream
/// retains all state.
///
/// # Errors
///
/// Returns the stream's terminal [`TurnError`] when the turn fails, or
/// [`TurnError::Incomplete`] when the stream ends without a terminal item.
pub async fn drive_turn(
    stream: &mut TurnStream<'_>,
    mut on_event: impl FnMut(AgentEvent),
) -> Result<TurnResult, TurnError> {
    let mut usage = Usage::default();
    while let Some(item) = stream.next().await {
        match item? {
            TurnStreamEvent::Event(event) => {
                if let AgentEvent::Usage { usage: observed } = &event {
                    usage += *observed;
                }
                on_event(event);
            }
            TurnStreamEvent::Finished(result) => return Ok(result),
        }
    }
    Err(TurnError::Incomplete { usage })
}

/// Drives a turn stream to its terminal item, ignoring progress events.
///
/// This is [`drive_turn`] with a no-op event callback.
///
/// # Errors
///
/// Returns the stream's terminal [`TurnError`] when the turn fails, or
/// [`TurnError::Incomplete`] when the stream ends without a terminal item.
pub async fn drain_turn(stream: &mut TurnStream<'_>) -> Result<TurnResult, TurnError> {
    drive_turn(stream, |_| {}).await
}

/// Everything one turn invocation needs from the host.
#[derive(Debug)]
pub struct TurnCall<'a> {
    /// The host-owned session the turn appends facts to.
    pub session: &'a mut TurnSession,
    /// Per-request tracing, deadline, cancellation, and host extensions.
    pub context: &'a RequestContext,
    /// The user prompt that starts the turn.
    pub prompt: Prompt,
    /// Optional JSON Schema constraining the final answer.
    pub output_schema: Option<&'a serde_json::Value>,
}

/// The turn-level seam layers wrap.
pub trait TurnService: Send + Sync {
    /// Runs one turn and returns its event stream.
    ///
    /// The stream borrows the session and context from `call`; it does not
    /// borrow `self`, so a service can be shared while sessions are exclusive.
    fn run_turn<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a;
}

/// Wraps a turn service with additional behavior.
pub trait Layer<S> {
    /// The wrapped service this layer produces.
    type Service: TurnService;

    /// Wraps `inner`.
    fn layer(&self, inner: S) -> Self::Service;
}

pub(crate) fn boxed_stream<'a>(
    future: impl Future<Output = Result<TurnResult, TurnError>> + Send + 'a,
    rx: mpsc::Receiver<AgentEvent>,
    clock: ActiveClock,
) -> TurnStream<'a> {
    Box::pin(TurnStreamDriver {
        future: Some(Box::pin(future)),
        rx,
        clock,
        terminal: None,
        last_yield: None,
        done: false,
    })
}

type EngineFuture<'a> = Pin<Box<dyn Future<Output = Result<TurnResult, TurnError>> + Send + 'a>>;

struct TurnStreamDriver<'a> {
    future: Option<EngineFuture<'a>>,
    rx: mpsc::Receiver<AgentEvent>,
    clock: ActiveClock,
    terminal: Option<Result<TurnResult, TurnError>>,
    last_yield: Option<Instant>,
    done: bool,
}

impl TurnStreamDriver<'_> {
    fn account_pause(&mut self) {
        if let Some(last) = self.last_yield.take() {
            let now = Instant::now();
            if now > last {
                self.clock.add_pause(now - last);
            }
        }
    }
}

impl Stream for TurnStreamDriver<'_> {
    type Item = Result<TurnStreamEvent, TurnError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        this.account_pause();
        loop {
            // Prefer buffered events so a slow consumer backpressures the engine.
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(event)) => {
                    this.last_yield = Some(Instant::now());
                    return Poll::Ready(Some(Ok(TurnStreamEvent::Event(event))));
                }
                Poll::Ready(None) => {
                    if let Some(terminal) = this.terminal.take() {
                        this.done = true;
                        let item = match terminal {
                            Ok(result) => Ok(TurnStreamEvent::Finished(result)),
                            Err(error) => Err(error),
                        };
                        return Poll::Ready(Some(item));
                    }
                }
                Poll::Pending => {}
            }

            if this.terminal.is_none() {
                if let Some(future) = this.future.as_mut() {
                    match future.as_mut().poll(cx) {
                        Poll::Ready(result) => {
                            this.future = None;
                            this.terminal = Some(result);
                            // Loop to drain events produced before completion.
                            continue;
                        }
                        Poll::Pending => {}
                    }
                }
            }

            // The receiver registration must happen after polling the future:
            // the future may have sent events and woken the receiver.
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(event)) => {
                    this.last_yield = Some(Instant::now());
                    return Poll::Ready(Some(Ok(TurnStreamEvent::Event(event))));
                }
                Poll::Ready(None) => {
                    if let Some(terminal) = this.terminal.take() {
                        this.done = true;
                        let item = match terminal {
                            Ok(result) => Ok(TurnStreamEvent::Finished(result)),
                            Err(error) => Err(error),
                        };
                        return Poll::Ready(Some(item));
                    }
                }
                Poll::Pending => {}
            }
            return Poll::Pending;
        }
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::Text;
    use agnes_provider::{StopReason, Usage};
    use futures_util::stream;

    use super::{TurnStream, TurnStreamEvent, drain_turn, drive_turn};
    use crate::{AgentEvent, TurnError, TurnResult};

    fn finished(text: &str) -> TurnResult {
        TurnResult {
            final_text: Text::from(text),
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    #[tokio::test]
    async fn drive_turn_forwards_events_and_returns_finished_result() {
        let mut stream: TurnStream<'_> = Box::pin(stream::iter(vec![
            Ok(TurnStreamEvent::Event(AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            })),
            Ok(TurnStreamEvent::Finished(finished("done"))),
        ]));
        let mut events = Vec::new();
        let result = drive_turn(&mut stream, |event| events.push(event))
            .await
            .unwrap();
        assert_eq!(result.final_text.as_str(), "done");
        assert_eq!(
            events,
            vec![AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn
            }]
        );
    }

    #[tokio::test]
    async fn drive_turn_returns_the_terminal_error_after_events() {
        let mut stream: TurnStream<'_> = Box::pin(stream::iter(vec![
            Ok(TurnStreamEvent::Event(AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            })),
            Err(TurnError::Stalled {
                after_ms: 5,
                usage: Usage::default(),
            }),
        ]));
        let mut events = 0;
        let result = drive_turn(&mut stream, |_| events += 1).await;
        assert!(matches!(
            result,
            Err(TurnError::Stalled { after_ms: 5, .. })
        ));
        assert_eq!(events, 1);
    }

    #[tokio::test]
    async fn drive_turn_incomplete_includes_observed_usage() {
        let consumed = Usage {
            input_tokens: 3,
            output_tokens: 5,
        };
        let mut stream: TurnStream<'_> = Box::pin(stream::iter(vec![
            Ok(TurnStreamEvent::Event(AgentEvent::Usage {
                usage: consumed,
            })),
            Ok(TurnStreamEvent::Event(AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            })),
        ]));
        let result = drive_turn(&mut stream, |_| {}).await;
        assert!(matches!(
            result,
            Err(TurnError::Incomplete { usage }) if usage == consumed
        ));
    }

    #[tokio::test]
    async fn drain_turn_ignores_events_and_returns_the_result() {
        let mut stream: TurnStream<'_> = Box::pin(stream::iter(vec![
            Ok(TurnStreamEvent::Event(AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            })),
            Ok(TurnStreamEvent::Finished(finished("drained"))),
        ]));
        let result = drain_turn(&mut stream).await.unwrap();
        assert_eq!(result.final_text.as_str(), "drained");
    }
}
