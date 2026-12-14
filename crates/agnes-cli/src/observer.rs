//! Streaming turn events to the terminal without blocking the turn task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use agnes_agent::{AgentEvent, RequestContext, TurnObserver};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::config::OutputFormat;
use crate::tui::UiObserver;

enum SinkItem {
    Event(AgentEvent),
    Notice(String),
    Flush(oneshot::Sender<()>),
}

/// Drops every event.
///
/// Workflow subcommands print only their final outcome, so their subagent
/// events must not stream to the terminal.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SilentObserver;

impl TurnObserver for SilentObserver {
    fn on_event(&self, _context: &RequestContext, _event: &AgentEvent) {}
}

/// Receives turn events and forwards them to a rendering task.
///
/// `on_event` only clones the event and sends it through an unbounded channel,
/// so the turn task never waits on the terminal.
#[derive(Clone, Debug)]
pub(crate) struct CliObserver {
    sender: mpsc::UnboundedSender<SinkItem>,
    saw_delta: Arc<AtomicBool>,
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

    /// Queues a line for the user.
    pub(crate) fn notice(&self, message: impl Into<String>) {
        match self {
            Self::Cli(observer) => observer.notice(message),
            Self::Ui(observer) => observer.notice(message),
        }
    }

    /// Waits until every queued event has been written.
    pub(crate) async fn flush(&self) {
        if let Self::Cli(observer) = self {
            observer.flush().await;
        }
    }
}

impl TurnObserver for MainObserver {
    fn on_event(&self, context: &RequestContext, event: &AgentEvent) {
        match self {
            Self::Cli(observer) => observer.on_event(context, event),
            Self::Ui(observer) => observer.on_event(context, event),
        }
    }
}

impl CliObserver {
    /// Starts the rendering task for `format`.
    pub(crate) fn spawn(format: OutputFormat) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let saw_delta = Arc::new(AtomicBool::new(false));
        let input_tokens = Arc::new(AtomicU32::new(0));
        tokio::spawn(render_loop(receiver, format, Arc::clone(&saw_delta)));
        Self {
            sender,
            saw_delta,
            input_tokens,
        }
    }

    /// Clears the per-turn "streamed text" flag.
    pub(crate) fn begin_turn(&self) {
        self.saw_delta.store(false, Ordering::Relaxed);
    }

    /// The input-token count reported by the most recent provider response.
    pub(crate) fn input_tokens(&self) -> u32 {
        self.input_tokens.load(Ordering::Relaxed)
    }

    /// Queues a line for stderr.
    pub(crate) fn notice(&self, message: impl Into<String>) {
        let _ = self.sender.send(SinkItem::Notice(message.into()));
    }

    /// Waits until every queued event has been written.
    pub(crate) async fn flush(&self) {
        let (sender, receiver) = oneshot::channel();
        if self.sender.send(SinkItem::Flush(sender)).is_ok() {
            let _ = receiver.await;
        }
    }
}

impl TurnObserver for CliObserver {
    fn on_event(&self, _context: &RequestContext, event: &AgentEvent) {
        match event {
            AgentEvent::AssistantDelta { .. } => {
                self.saw_delta.store(true, Ordering::Relaxed);
            }
            AgentEvent::Usage { usage } => {
                self.input_tokens
                    .store(usage.input_tokens, Ordering::Relaxed);
            }
            _ => {}
        }
        let _ = self.sender.send(SinkItem::Event(event.clone()));
    }
}

async fn render_loop(
    mut receiver: mpsc::UnboundedReceiver<SinkItem>,
    format: OutputFormat,
    saw_delta: Arc<AtomicBool>,
) {
    let mut out = tokio::io::stdout();
    let mut err = tokio::io::stderr();
    while let Some(item) = receiver.recv().await {
        let result = match item {
            SinkItem::Event(event) => render(&mut out, &mut err, format, &saw_delta, &event).await,
            SinkItem::Notice(message) => write_line(&mut err, &message).await,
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
            let _ = write_line(&mut err, &format!("could not write output: {error}")).await;
        }
    }
}

async fn render<W, E>(
    out: &mut W,
    err: &mut E,
    format: OutputFormat,
    saw_delta: &AtomicBool,
    event: &AgentEvent,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    match format {
        OutputFormat::Json => Ok(()),
        OutputFormat::StreamJson => {
            let Ok(line) = serde_json::to_string(event) else {
                return Ok(());
            };
            out.write_all(line.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await
        }
        OutputFormat::Text => match event {
            AgentEvent::AssistantDelta { text } => {
                out.write_all(text.as_str().as_bytes()).await?;
                out.flush().await
            }
            AgentEvent::ToolStarted { name, .. } => write_line(err, &format!("→ {name}")).await,
            AgentEvent::ToolFinished {
                name,
                is_error: true,
                ..
            } => write_line(err, &format!("✗ {name} failed")).await,
            AgentEvent::Error { message, .. } => {
                write_line(err, &format!("error: {message}")).await
            }
            AgentEvent::Result { text } => {
                if saw_delta.load(Ordering::Relaxed) {
                    out.write_all(b"\n").await?;
                } else {
                    out.write_all(text.as_str().as_bytes()).await?;
                    out.write_all(b"\n").await?;
                }
                out.flush().await
            }
            _ => Ok(()),
        },
    }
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
    use agnes_agent::{AgentEvent, RequestContext, Text, TurnObserver, Usage};
    use agnes_provider::StopReason;

    use crate::config::OutputFormat;

    use super::CliObserver;

    #[tokio::test]
    async fn tracks_streamed_text_and_usage_per_turn() {
        let observer = CliObserver::spawn(OutputFormat::Json);

        observer.on_event(
            &RequestContext::new(),
            &AgentEvent::AssistantDelta {
                text: Text::from("hi"),
            },
        );
        observer.on_event(
            &RequestContext::new(),
            &AgentEvent::Usage {
                usage: Usage {
                    input_tokens: 123,
                    output_tokens: 7,
                },
            },
        );
        observer.flush().await;

        assert_eq!(observer.input_tokens(), 123);

        observer.begin_turn();
        observer.on_event(
            &RequestContext::new(),
            &AgentEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        );
        observer.flush().await;
    }
}
