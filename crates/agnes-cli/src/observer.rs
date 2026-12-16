//! Rendering turn stream items to the terminal without blocking the turn task.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use agnes_agent::{AgentEvent, TurnError, TurnResult, Usage};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::config::OutputFormat;
use crate::transcript::{Output, Transcript};
use crate::tui::UiObserver;

enum SinkItem {
    BeginTurn,
    Event(AgentEvent),
    Finished(TurnResult),
    Failed { message: String, usage: Usage },
    Notice(String),
    Flush(oneshot::Sender<()>),
}

/// Sends turn stream items and notices to a rendering task.
///
/// Each method only clones or formats the item and sends it through an
/// unbounded channel, so the turn task never waits on the terminal.
#[derive(Clone, Debug)]
pub(crate) struct CliObserver {
    sender: mpsc::UnboundedSender<SinkItem>,
    input_tokens: Arc<AtomicU32>,
}

/// Where the main agent's output goes: the terminal UI or the streaming CLI.
#[derive(Debug, Clone)]
pub(crate) enum MainObserver {
    /// Full-screen terminal UI.
    Ui(UiObserver),
    /// Streamed lines and text.
    Cli(CliObserver),
}

impl MainObserver {
    /// Clears the per-turn "streamed text" state.
    pub(crate) fn begin_turn(&self) {
        if let Self::Cli(observer) = self {
            observer.begin_turn();
        }
    }

    /// The input-token count reported by the most recent provider response.
    ///
    /// The terminal UI shows this in its header instead of exposing it.
    pub(crate) fn input_tokens(&self) -> u32 {
        match self {
            Self::Cli(observer) => observer.input_tokens(),
            Self::Ui(_) => 0,
        }
    }

    /// Forwards one progress event.
    pub(crate) fn event(&self, event: AgentEvent) {
        match self {
            Self::Cli(observer) => observer.event(event),
            Self::Ui(observer) => observer.event(event),
        }
    }

    /// Reports the successful end of a turn.
    pub(crate) fn finished(&self, result: TurnResult) {
        match self {
            Self::Cli(observer) => observer.finished(result),
            Self::Ui(observer) => observer.finished(result),
        }
    }

    /// Reports the terminal failure of a turn.
    pub(crate) fn failed(&self, error: &TurnError) {
        match self {
            Self::Cli(observer) => observer.failed(error),
            Self::Ui(observer) => observer.failed(error),
        }
    }

    /// Queues a line for the user.
    pub(crate) fn notice(&self, message: impl Into<String>) {
        match self {
            Self::Cli(observer) => observer.notice(message),
            Self::Ui(observer) => observer.notice(message),
        }
    }

    /// Waits until every queued item has been written.
    pub(crate) async fn flush(&self) {
        if let Self::Cli(observer) = self {
            observer.flush().await;
        }
    }
}

impl CliObserver {
    /// Starts the rendering task for `format`.
    pub(crate) fn spawn(format: OutputFormat) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let input_tokens = Arc::new(AtomicU32::new(0));
        tokio::spawn(render_loop(receiver, format, Arc::clone(&input_tokens)));
        Self {
            sender,
            input_tokens,
        }
    }

    /// Queues the start of a new turn.
    pub(crate) fn begin_turn(&self) {
        let _ = self.sender.send(SinkItem::BeginTurn);
    }

    /// The input-token count reported by the most recent provider response.
    pub(crate) fn input_tokens(&self) -> u32 {
        self.input_tokens.load(Ordering::Relaxed)
    }

    /// Queues a line for stderr.
    pub(crate) fn notice(&self, message: impl Into<String>) {
        let _ = self.sender.send(SinkItem::Notice(message.into()));
    }

    /// Queues one progress event.
    pub(crate) fn event(&self, event: AgentEvent) {
        let _ = self.sender.send(SinkItem::Event(event));
    }

    /// Queues the terminal result of a turn.
    pub(crate) fn finished(&self, result: TurnResult) {
        let _ = self.sender.send(SinkItem::Finished(result));
    }

    /// Queues the terminal failure of a turn.
    pub(crate) fn failed(&self, error: &TurnError) {
        let _ = self.sender.send(SinkItem::Failed {
            message: error.to_string(),
            usage: error.usage(),
        });
    }

    /// Waits until every queued item has been written.
    pub(crate) async fn flush(&self) {
        let (sender, receiver) = oneshot::channel();
        if self.sender.send(SinkItem::Flush(sender)).is_ok() {
            let _ = receiver.await;
        }
    }
}

async fn render_loop(
    receiver: mpsc::UnboundedReceiver<SinkItem>,
    format: OutputFormat,
    input_tokens: Arc<AtomicU32>,
) {
    let mut out = tokio::io::stdout();
    let mut err = tokio::io::stderr();
    render_items(&mut out, &mut err, receiver, format, input_tokens).await;
}

async fn render_items<W, E>(
    out: &mut W,
    err: &mut E,
    mut receiver: mpsc::UnboundedReceiver<SinkItem>,
    format: OutputFormat,
    input_tokens: Arc<AtomicU32>,
) where
    W: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let mut transcript = Transcript::new();
    while let Some(item) = receiver.recv().await {
        let result = match item {
            SinkItem::BeginTurn => {
                transcript.begin_turn();
                Ok(())
            }
            SinkItem::Event(event) => {
                let raw = match format {
                    OutputFormat::StreamJson => encode_event(&event),
                    OutputFormat::Text | OutputFormat::Json => None,
                };
                let output = transcript.event(event);
                input_tokens.store(transcript.input_tokens(), Ordering::Relaxed);
                match format {
                    OutputFormat::StreamJson => write_optional_line(out, raw).await,
                    OutputFormat::Text => render_output(out, err, output).await,
                    OutputFormat::Json => Ok(()),
                }
            }
            SinkItem::Finished(result) => {
                let raw = match format {
                    OutputFormat::StreamJson => encode_finished(&result),
                    OutputFormat::Text | OutputFormat::Json => None,
                };
                let output = transcript.finished(&result);
                match format {
                    OutputFormat::StreamJson => write_optional_line(out, raw).await,
                    OutputFormat::Text => render_output(out, err, output).await,
                    OutputFormat::Json => Ok(()),
                }
            }
            SinkItem::Failed { message, usage } => {
                let raw = match format {
                    OutputFormat::StreamJson => encode_failure(&message, usage),
                    OutputFormat::Text | OutputFormat::Json => None,
                };
                let output = transcript.failed(&message);
                match format {
                    OutputFormat::StreamJson => write_optional_line(out, raw).await,
                    OutputFormat::Text => render_output(out, err, output).await,
                    OutputFormat::Json => Ok(()),
                }
            }
            SinkItem::Notice(message) => {
                let output = transcript.notice(message);
                render_output(out, err, output).await
            }
            SinkItem::Flush(done) => {
                let result = async {
                    out.flush().await?;
                    err.flush().await
                }
                .await;
                let _ = done.send(());
                result
            }
        };
        if let Err(error) = result {
            let _ = write_line(err, &format!("Could not write output: {error}.")).await;
        }
        transcript.clear_entries();
    }
}

async fn render_output<W, E>(
    out: &mut W,
    err: &mut E,
    output: impl Into<Option<Output>>,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    match output.into() {
        None => Ok(()),
        Some(Output::Delta(text)) => {
            out.write_all(text.as_bytes()).await?;
            out.flush().await
        }
        Some(Output::StderrLine(line)) => write_line(err, &line).await,
        Some(Output::Final(text)) => {
            out.write_all(text.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await
        }
        Some(Output::Newline) => {
            out.write_all(b"\n").await?;
            out.flush().await
        }
    }
}

async fn write_optional_line<W>(writer: &mut W, line: Option<String>) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    match line {
        Some(line) => write_line(writer, &line).await,
        None => Ok(()),
    }
}

fn encode_event(event: &AgentEvent) -> Option<String> {
    serde_json::to_string(event).ok()
}

fn encode_finished(result: &TurnResult) -> Option<String> {
    let mut value = serde_json::to_value(result).ok()?;
    value.as_object_mut()?.insert(
        "type".to_owned(),
        serde_json::Value::String("finished".to_owned()),
    );
    serde_json::to_string(&value).ok()
}

fn encode_failure(message: &str, usage: Usage) -> Option<String> {
    serde_json::to_string(&serde_json::json!({
        "type": "error",
        "message": message,
        "usage": usage,
    }))
    .ok()
}

async fn write_line<W>(writer: &mut W, line: &str) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use agnes_agent::{AgentEvent, StopReason, Text, TurnResult, Usage};
    use tokio::sync::mpsc;

    use crate::config::OutputFormat;

    use super::{
        CliObserver, SinkItem, encode_event, encode_failure, encode_finished, render_items,
    };

    #[tokio::test]
    async fn tracks_streamed_text_and_usage_per_turn() {
        let observer = CliObserver::spawn(OutputFormat::Json);

        observer.event(AgentEvent::AssistantDelta {
            text: Text::from("hi"),
        });
        observer.event(AgentEvent::Usage {
            usage: Usage {
                input_tokens: 123,
                output_tokens: 7,
            },
        });
        observer.flush().await;

        assert_eq!(observer.input_tokens(), 123);

        observer.begin_turn();
        observer.event(AgentEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        observer.flush().await;
    }

    #[test]
    fn stream_json_emits_events_and_a_finished_line() {
        let event = AgentEvent::AssistantDelta {
            text: Text::from("hi"),
        };
        let result = TurnResult {
            final_text: Text::from("hi"),
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 3,
                output_tokens: 4,
            },
        };

        let event_line: serde_json::Value =
            serde_json::from_str(&encode_event(&event).unwrap()).unwrap();
        let finished_line: serde_json::Value =
            serde_json::from_str(&encode_finished(&result).unwrap()).unwrap();

        assert_eq!(event_line["type"], "assistant_delta");
        assert_eq!(finished_line["type"], "finished");
        assert_eq!(finished_line["final_text"], "hi");
        assert_eq!(finished_line["usage"]["input_tokens"], 3);
    }

    #[test]
    fn stream_json_encodes_terminal_errors() {
        let line: serde_json::Value = serde_json::from_str(
            &encode_failure(
                "provider error",
                Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(line["type"], "error");
        assert_eq!(line["message"], "provider error");
        assert_eq!(line["usage"]["output_tokens"], 2);
    }

    fn text_result(text: &str) -> TurnResult {
        TurnResult {
            final_text: Text::from(text),
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    #[tokio::test]
    async fn text_render_items_writes_streamed_fallback_and_stderr_output() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let input_tokens = Arc::new(AtomicU32::new(0));
        let mut out = Vec::new();
        let mut err = Vec::new();

        sender.send(SinkItem::BeginTurn).expect("receiver is open");
        sender
            .send(SinkItem::Event(AgentEvent::AssistantDelta {
                text: Text::from("hi"),
            }))
            .expect("receiver is open");
        sender
            .send(SinkItem::Event(AgentEvent::Usage {
                usage: Usage {
                    input_tokens: 7,
                    output_tokens: 1,
                },
            }))
            .expect("receiver is open");
        sender
            .send(SinkItem::Finished(text_result("hi")))
            .expect("receiver is open");
        sender.send(SinkItem::BeginTurn).expect("receiver is open");
        sender
            .send(SinkItem::Finished(text_result("bye")))
            .expect("receiver is open");
        sender
            .send(SinkItem::Notice("warn".to_owned()))
            .expect("receiver is open");
        sender
            .send(SinkItem::Failed {
                message: "boom".to_owned(),
                usage: Usage::default(),
            })
            .expect("receiver is open");
        drop(sender);

        render_items(
            &mut out,
            &mut err,
            receiver,
            OutputFormat::Text,
            Arc::clone(&input_tokens),
        )
        .await;

        assert_eq!(out, b"hi\nbye\n");
        assert_eq!(err, b"warn\nerror: boom\n");
        assert_eq!(input_tokens.load(Ordering::Relaxed), 7);
    }
}
