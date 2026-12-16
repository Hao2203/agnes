//! Pure transcript reduction shared by the text and terminal UI adapters.
//!
//! The reducer owns the display-level state derived from turn events: the
//! transcript entries, whether assistant text streamed during the current
//! turn, and the latest input-token count. It performs no I/O and knows
//! nothing about ratatui; adapters translate its effects and entries into
//! terminal output or widgets.

use agnes_agent::{AgentEvent, TurnResult};

/// One line or block of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    /// A prompt the user submitted.
    User(String),
    /// Assistant text, either streamed or taken from the final result.
    Assistant(String),
    /// A tool lifecycle line.
    Tool(String),
    /// A host notice or command help line.
    Notice(String),
    /// A terminal failure line.
    Error(String),
}

/// A display effect produced by reducing one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Output {
    /// Streamed assistant text written without a trailing newline.
    Delta(String),
    /// A complete line for stderr.
    StderrLine(String),
    /// Final assistant text written with a trailing newline.
    Final(String),
    /// Finishes a streamed answer with a newline.
    Newline,
}

/// Display state accumulated while reducing a turn stream.
#[derive(Debug, Default)]
pub(crate) struct Transcript {
    entries: Vec<Entry>,
    /// Index of the assistant entry the current stream is appending to.
    streaming: Option<usize>,
    /// Whether any assistant text streamed during the current turn.
    streamed: bool,
    input_tokens: u32,
}

impl Transcript {
    /// Creates an empty transcript.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The transcript entries in display order.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The input-token count reported by the most recent provider response.
    pub(crate) fn input_tokens(&self) -> u32 {
        self.input_tokens
    }

    /// Appends a submitted user prompt.
    pub(crate) fn push_user(&mut self, text: String) {
        self.entries.push(Entry::User(text));
    }

    /// Clears per-turn streaming state before a new turn starts.
    pub(crate) fn begin_turn(&mut self) {
        self.streaming = None;
        self.streamed = false;
    }

    /// Stops appending streamed text without clearing the turn's streamed flag.
    pub(crate) fn end_turn(&mut self) {
        self.streaming = None;
    }

    /// Drops retained display entries; streaming adapters only need the
    /// turn-level flags and the latest token count.
    pub(crate) fn clear_entries(&mut self) {
        self.entries.clear();
        self.streaming = None;
    }

    /// Reduces one progress event into entries and an optional display effect.
    pub(crate) fn event(&mut self, event: AgentEvent) -> Option<Output> {
        match event {
            AgentEvent::AssistantDelta { text } => {
                if self.streaming.is_none() {
                    self.entries.push(Entry::Assistant(String::new()));
                    self.streaming = Some(self.entries.len() - 1);
                }
                if let Some(index) = self.streaming
                    && let Some(Entry::Assistant(current)) = self.entries.get_mut(index)
                {
                    current.push_str(text.as_str());
                }
                self.streamed = true;
                Some(Output::Delta(text.as_str().to_owned()))
            }
            AgentEvent::ToolStarted { name, .. } => {
                self.streaming = None;
                let line = format!("→ {name}");
                self.entries.push(Entry::Tool(line.clone()));
                Some(Output::StderrLine(line))
            }
            AgentEvent::ToolFinished {
                name,
                is_error: true,
                ..
            } => {
                self.streaming = None;
                let line = format!("✗ {name} failed");
                self.entries.push(Entry::Tool(line.clone()));
                Some(Output::StderrLine(line))
            }
            AgentEvent::Usage { usage } => {
                self.input_tokens = usage.input_tokens;
                None
            }
            _ => None,
        }
    }

    /// Reduces the successful terminal result.
    pub(crate) fn finished(&mut self, result: &TurnResult) -> Output {
        self.streaming = None;
        if self.streamed {
            Output::Newline
        } else {
            let text = result.final_text.as_str().to_owned();
            self.entries.push(Entry::Assistant(text.clone()));
            Output::Final(text)
        }
    }

    /// Reduces a terminal failure message.
    pub(crate) fn failed(&mut self, message: &str) -> Output {
        self.streaming = None;
        let line = format!("error: {message}");
        self.entries.push(Entry::Error(line.clone()));
        Output::StderrLine(line)
    }

    /// Reduces a host notice line.
    pub(crate) fn notice(&mut self, message: String) -> Output {
        self.entries.push(Entry::Notice(message.clone()));
        Output::StderrLine(message)
    }
}

#[cfg(test)]
mod tests {
    use agnes_agent::{AgentEvent, StopReason, Text, TurnResult, Usage};

    use super::{Entry, Output, Transcript};

    fn result(text: &str) -> TurnResult {
        TurnResult {
            final_text: Text::from(text),
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    #[test]
    fn streamed_text_is_appended_once_and_finished_emits_a_newline() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        let first = transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("hel"),
        });
        let second = transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("lo"),
        });
        let finished = transcript.finished(&result("hello"));

        assert_eq!(first, Some(Output::Delta("hel".to_owned())));
        assert_eq!(second, Some(Output::Delta("lo".to_owned())));
        assert_eq!(finished, Output::Newline);
        assert_eq!(
            transcript.entries(),
            &[Entry::Assistant("hello".to_owned())]
        );
    }

    #[test]
    fn a_result_without_deltas_becomes_an_assistant_entry_and_final_output() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        let output = transcript.finished(&result("hello"));
        assert_eq!(output, Output::Final("hello".to_owned()));
        assert_eq!(
            transcript.entries(),
            &[Entry::Assistant("hello".to_owned())]
        );
    }

    #[test]
    fn tools_usage_and_failures_reduce_to_lines_and_state() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        let started = transcript.event(AgentEvent::ToolStarted {
            id: "call-1".try_into().unwrap(),
            name: "Bash".try_into().unwrap(),
            input: serde_json::json!({}),
        });
        let failed = transcript.event(AgentEvent::ToolFinished {
            id: "call-1".try_into().unwrap(),
            name: "Bash".try_into().unwrap(),
            output: Text::from("boom"),
            is_error: true,
        });
        let usage = transcript.event(AgentEvent::Usage {
            usage: Usage {
                input_tokens: 42,
                output_tokens: 3,
            },
        });

        assert_eq!(started, Some(Output::StderrLine("→ Bash".to_owned())));
        assert_eq!(failed, Some(Output::StderrLine("✗ Bash failed".to_owned())));
        assert_eq!(usage, None);
        assert_eq!(transcript.input_tokens(), 42);
        assert_eq!(
            transcript.entries(),
            &[
                Entry::Tool("→ Bash".to_owned()),
                Entry::Tool("✗ Bash failed".to_owned()),
            ]
        );
    }

    #[test]
    fn a_delta_after_a_tool_starts_a_new_assistant_entry() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("before"),
        });
        transcript.event(AgentEvent::ToolStarted {
            id: "call-1".try_into().unwrap(),
            name: "Read".try_into().unwrap(),
            input: serde_json::json!({}),
        });
        transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("after"),
        });
        assert_eq!(
            transcript.entries(),
            &[
                Entry::Assistant("before".to_owned()),
                Entry::Tool("→ Read".to_owned()),
                Entry::Assistant("after".to_owned()),
            ]
        );
    }

    #[test]
    fn a_new_turn_resets_the_streamed_flag() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("draft"),
        });
        transcript.begin_turn();
        assert_eq!(
            transcript.finished(&result("final")),
            Output::Final("final".to_owned())
        );
        assert_eq!(
            transcript.entries(),
            &[
                Entry::Assistant("draft".to_owned()),
                Entry::Assistant("final".to_owned()),
            ]
        );
    }

    #[test]
    fn failures_and_notices_share_the_error_and_notice_lines() {
        let mut transcript = Transcript::new();
        assert_eq!(
            transcript.failed("provider error"),
            Output::StderrLine("error: provider error".to_owned())
        );
        assert_eq!(
            transcript.notice("turn cancelled".to_owned()),
            Output::StderrLine("turn cancelled".to_owned())
        );
        assert_eq!(
            transcript.entries(),
            &[
                Entry::Error("error: provider error".to_owned()),
                Entry::Notice("turn cancelled".to_owned()),
            ]
        );
    }

    #[test]
    fn clear_entries_preserves_turn_flags_and_usage() {
        let mut transcript = Transcript::new();
        transcript.begin_turn();
        transcript.event(AgentEvent::AssistantDelta {
            text: Text::from("draft"),
        });
        transcript.event(AgentEvent::Usage {
            usage: Usage {
                input_tokens: 42,
                output_tokens: 1,
            },
        });
        transcript.clear_entries();

        assert_eq!(transcript.entries(), []);
        assert_eq!(transcript.input_tokens(), 42);
        assert_eq!(transcript.finished(&result("draft")), Output::Newline);
    }
}
