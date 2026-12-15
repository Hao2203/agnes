//! Full-screen terminal UI for the interactive REPL.
//!
//! The terminal thread owns the screen: it reads keys and paints the
//! transcript, the input line, and approval questions. The turn loop runs on
//! the async runtime and communicates through [`UiEvent`] and [`UiCommand`],
//! so a turn never blocks on terminal I/O and a question is always visible
//! while the turn waits for its answer.

use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agnes_agent::{
    Agent, AgentEvent, Cancellation, Prompt, RequestContext, ToolAccess, TurnCall, TurnError,
    TurnResult, TurnSession, TurnStream, TurnStreamEvent, Usage,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{Hide, Show};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthChar;

use crate::policy::{ApprovalView, Decision, Prompter};

/// How long the terminal thread sleeps between checks for queued updates.
const POLL: Duration = Duration::from_millis(30);

/// How many transcript lines one scroll key moves.
const SCROLL_STEP: u16 = 3;

/// What the terminal sends to the turn loop.
#[derive(Debug)]
pub(crate) enum UiCommand {
    /// Run a turn for this prompt.
    Submit(String),
    /// Cancel the running turn.
    Interrupt,
    /// Leave the program.
    Exit,
}

/// What the turn loop (and the tools it runs) sends to the terminal.
#[derive(Debug)]
pub(crate) enum UiEvent {
    /// One observation from the running turn.
    Agent(AgentEvent),
    /// The running turn completed with this result.
    Finished(TurnResult),
    /// The running turn failed with this message.
    Failed(String),
    /// A line for the transcript.
    Notice(String),
    /// A tool is waiting for the user's answer.
    Approval {
        view: ApprovalView,
        responder: oneshot::Sender<Decision>,
    },
    /// The running turn is over, whatever its outcome.
    TurnEnded,
}

/// The sending half of both channels, shared by the turn loop, the observer,
/// and the approval prompter.
#[derive(Debug, Clone)]
pub(crate) struct UiChannels {
    pub(crate) events: UnboundedSender<UiEvent>,
    pub(crate) commands: UnboundedSender<UiCommand>,
}

/// Creates the channels and the two receiving ends the UI and turn loop need.
pub(crate) fn channels() -> (
    UiChannels,
    UnboundedReceiver<UiEvent>,
    UnboundedReceiver<UiCommand>,
) {
    let (events, event_rx) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::unbounded_channel();
    (UiChannels { events, commands }, event_rx, command_rx)
}

/// Forwards turn events into the terminal UI.
#[derive(Debug, Clone)]
pub(crate) struct UiObserver {
    events: UnboundedSender<UiEvent>,
}

impl UiObserver {
    pub(crate) fn new(events: UnboundedSender<UiEvent>) -> Self {
        Self { events }
    }

    pub(crate) fn event(&self, event: AgentEvent) {
        let _ = self.events.send(UiEvent::Agent(event));
    }

    pub(crate) fn finished(&self, result: TurnResult) {
        let _ = self.events.send(UiEvent::Finished(result));
    }

    pub(crate) fn failed(&self, error: &TurnError) {
        let _ = self.events.send(UiEvent::Failed(error.to_string()));
    }

    pub(crate) fn notice(&self, message: impl Into<String>) {
        let _ = self.events.send(UiEvent::Notice(message.into()));
    }
}

/// Asks approval questions through the terminal UI.
#[derive(Debug, Clone)]
pub(crate) struct UiPrompter {
    events: UnboundedSender<UiEvent>,
}

impl UiPrompter {
    pub(crate) fn new(events: UnboundedSender<UiEvent>) -> Self {
        Self { events }
    }
}

#[async_trait]
impl Prompter for UiPrompter {
    async fn prompt(&self, view: ApprovalView) -> Decision {
        let (responder, decision) = oneshot::channel();
        if self
            .events
            .send(UiEvent::Approval { view, responder })
            .is_err()
        {
            return Decision::Deny;
        }
        decision.await.unwrap_or(Decision::Deny)
    }
}

/// Runs the interactive session until the user leaves.
///
/// The terminal is switched to raw mode and the alternate screen here, then
/// handed to its own thread; the async side drives turns.
pub(crate) async fn run(
    agent: Agent,
    mut session: TurnSession,
    model: String,
    ui: UiChannels,
    events: UnboundedReceiver<UiEvent>,
    mut commands: UnboundedReceiver<UiCommand>,
) -> Result<()> {
    let quit = Arc::new(AtomicBool::new(false));
    let terminal = setup_terminal().context("could not start the terminal UI")?;
    let ui_thread = std::thread::Builder::new()
        .name("agnes-tui".to_owned())
        .spawn({
            let quit = Arc::clone(&quit);
            let commands = ui.commands.clone();
            move || run_terminal(terminal, events, &commands, &quit, model)
        })
        .context("could not start the terminal UI thread")?;

    let mut outcome = Ok(());
    loop {
        let Some(command) = commands.recv().await else {
            break;
        };
        match command {
            UiCommand::Submit(text) => {
                if run_turn(&agent, &mut session, text, &ui.events, &mut commands).await
                    == TurnFlow::Exit
                {
                    break;
                }
                let _ = ui.events.send(UiEvent::TurnEnded);
            }
            // Esc reaches the turn loop only while it is idle when a turn
            // ends between the key and this read; there is nothing to stop.
            UiCommand::Interrupt => {}
            UiCommand::Exit => break,
        }
    }
    quit.store(true, Ordering::Relaxed);
    if ui_thread.join().is_err() {
        outcome = Err(anyhow::anyhow!(
            "the terminal UI thread stopped unexpectedly"
        ));
    }
    outcome
}

/// Whether the turn loop should keep accepting prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnFlow {
    Continue,
    Exit,
}

/// Runs one turn, cancelling it when the terminal asks, and reports whether
/// the program should keep going.
async fn run_turn(
    agent: &Agent,
    session: &mut TurnSession,
    text: String,
    events: &UnboundedSender<UiEvent>,
    commands: &mut UnboundedReceiver<UiCommand>,
) -> TurnFlow {
    let prompt = match Prompt::try_from(text) {
        Ok(prompt) => prompt,
        Err(error) => {
            let _ = events.send(UiEvent::Notice(format!("error: {error}")));
            return TurnFlow::Continue;
        }
    };
    let cancellation = Cancellation::new();
    let context = RequestContext::new().with_cancellation(cancellation.clone());
    let mut stream = match agent
        .run_turn(TurnCall {
            session,
            context: &context,
            prompt,
            output_schema: None,
        })
        .await
    {
        Ok(stream) => stream,
        Err(error) => {
            let _ = events.send(UiEvent::Failed(error.to_string()));
            return TurnFlow::Continue;
        }
    };
    loop {
        tokio::select! {
            item = stream.next() => match item {
                Some(Ok(TurnStreamEvent::Event(event))) => {
                    let _ = events.send(UiEvent::Agent(event));
                }
                Some(Ok(TurnStreamEvent::Finished(result))) => {
                    let _ = events.send(UiEvent::Finished(result));
                    return TurnFlow::Continue;
                }
                Some(Err(error)) => {
                    let _ = events.send(UiEvent::Failed(error.to_string()));
                    return TurnFlow::Continue;
                }
                None => {
                    let _ = events.send(UiEvent::Failed(
                        TurnError::Incomplete { usage: Usage::default() }.to_string(),
                    ));
                    return TurnFlow::Continue;
                }
            },
            command = commands.recv() => match command {
                Some(UiCommand::Interrupt) => {
                    cancellation.cancel();
                    // Drive the turn to its rollback before accepting another
                    // prompt.
                    drain_turn(&mut stream, events).await;
                    let _ = events.send(UiEvent::Notice("turn cancelled".to_owned()));
                    return TurnFlow::Continue;
                }
                Some(UiCommand::Exit) | None => {
                    cancellation.cancel();
                    drain_turn(&mut stream, events).await;
                    return TurnFlow::Exit;
                }
                // The terminal refuses a second prompt while a turn runs.
                Some(UiCommand::Submit(_)) => {}
            },
        }
    }
}

/// Consumes a cancelled turn's stream to its terminal item so the session is
/// rolled back before another turn starts.
async fn drain_turn(stream: &mut TurnStream<'_>, events: &UnboundedSender<UiEvent>) {
    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnStreamEvent::Event(event)) => {
                let _ = events.send(UiEvent::Agent(event));
            }
            Ok(TurnStreamEvent::Finished(_)) | Err(_) => break,
        }
    }
}

fn setup_terminal() -> io::Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste, Hide)?;
    match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(terminal) => Ok(terminal),
        Err(error) => {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                LeaveAlternateScreen,
                DisableBracketedPaste,
                Show
            );
            Err(error)
        }
    }
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        Show
    );
    let _ = terminal.show_cursor();
}

fn run_terminal(
    mut terminal: Terminal<CrosstermBackend<Stdout>>,
    mut events: UnboundedReceiver<UiEvent>,
    commands: &UnboundedSender<UiCommand>,
    quit: &AtomicBool,
    model: String,
) {
    let mut app = App::new(model);
    let mut redraw = true;
    while !quit.load(Ordering::Relaxed) {
        while let Ok(event) = events.try_recv() {
            app.apply(event);
            redraw = true;
        }
        match event::poll(POLL) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    if let Some(command) = app.on_key(key) {
                        let _ = commands.send(command);
                    }
                    redraw = true;
                }
                Ok(Event::Paste(text)) => {
                    app.input.insert_str(&text);
                    redraw = true;
                }
                Ok(Event::Resize(_, _)) => redraw = true,
                _ => {}
            },
            Ok(false) => {}
            Err(_) => break,
        }
        // Paint the updates that arrived while the key was handled, so the
        // frame reflects them in the same pass.
        while let Ok(event) = events.try_recv() {
            app.apply(event);
            redraw = true;
        }
        if redraw && terminal.draw(|frame| app.render(frame)).is_err() {
            break;
        }
        redraw = false;
    }
    restore_terminal(&mut terminal);
}

/// One line of the transcript.
#[derive(Debug)]
enum Entry {
    User(String),
    Assistant(String),
    Tool(String),
    Notice(String),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ExitState {
    #[default]
    Idle,
    /// The first Ctrl-C: the next one leaves.
    Armed,
    /// The user asked to leave; input is ignored while the turn unwinds.
    Leaving,
}

#[derive(Debug)]
struct Approval {
    view: ApprovalView,
    responder: oneshot::Sender<Decision>,
}

#[derive(Debug, Default)]
struct Input {
    chars: Vec<char>,
    cursor: usize,
}

impl Input {
    fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    fn take(&mut self) -> String {
        self.cursor = 0;
        self.chars.drain(..).collect()
    }

    fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    fn insert_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.insert(match ch {
                '\r' | '\n' => ' ',
                _ => ch,
            });
        }
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.chars.len();
    }

    /// Display columns before the cursor.
    fn cursor_column(&self) -> usize {
        self.chars[..self.cursor]
            .iter()
            .map(|ch| ch.width().unwrap_or(0))
            .sum()
    }

    /// The text from `skip` columns on, and the cursor's column in it.
    fn view_from(&self, skip: usize) -> (String, usize) {
        let mut skipped = 0;
        let mut start = 0;
        while start < self.chars.len() && skipped < skip {
            skipped += self.chars[start].width().unwrap_or(0);
            start += 1;
        }
        let text = self.chars[start..].iter().collect();
        (text, self.cursor_column().saturating_sub(skipped))
    }
}

#[derive(Debug)]
struct App {
    model: String,
    entries: Vec<Entry>,
    /// Index of the assistant entry the current stream is appending to.
    streaming: Option<usize>,
    /// Whether any assistant text streamed during the current turn.
    streamed: bool,
    input: Input,
    running: bool,
    exit: ExitState,
    pending: VecDeque<Approval>,
    input_tokens: u32,
    /// Lines scrolled back from the bottom; zero follows the end.
    scroll_back: u16,
}

impl App {
    fn new(model: String) -> Self {
        Self {
            model,
            entries: Vec::new(),
            streaming: None,
            streamed: false,
            input: Input::default(),
            running: false,
            exit: ExitState::Idle,
            pending: VecDeque::new(),
            input_tokens: 0,
            scroll_back: 0,
        }
    }

    fn apply(&mut self, event: UiEvent) {
        match event {
            UiEvent::Agent(AgentEvent::AssistantDelta { text }) => {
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
            }
            UiEvent::Agent(AgentEvent::ToolStarted { name, .. }) => {
                self.streaming = None;
                self.entries.push(Entry::Tool(format!("→ {name}")));
            }
            UiEvent::Agent(AgentEvent::ToolFinished {
                name,
                is_error: true,
                ..
            }) => {
                self.streaming = None;
                self.entries.push(Entry::Tool(format!("✗ {name} failed")));
            }
            UiEvent::Agent(AgentEvent::Usage { usage }) => {
                self.input_tokens = usage.input_tokens;
            }
            UiEvent::Agent(_) => {}
            UiEvent::Finished(result) => {
                if !self.streamed {
                    self.entries
                        .push(Entry::Assistant(result.final_text.as_str().to_owned()));
                }
                self.streaming = None;
            }
            UiEvent::Failed(message) => {
                self.streaming = None;
                self.entries.push(Entry::Error(format!("error: {message}")));
            }
            UiEvent::Notice(message) => self.entries.push(Entry::Notice(message)),
            UiEvent::Approval { view, responder } => {
                if self.exit == ExitState::Leaving {
                    let _ = responder.send(Decision::Deny);
                } else {
                    self.pending.push_back(Approval { view, responder });
                }
            }
            UiEvent::TurnEnded => {
                self.running = false;
                self.streaming = None;
                // A question left over from a cancelled turn has no one
                // waiting for it.
                while let Some(approval) = self.pending.pop_front() {
                    let _ = approval.responder.send(Decision::Deny);
                }
            }
        }
        self.scroll_back = 0;
    }

    fn on_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if self.exit == ExitState::Leaving {
            return None;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.ctrl_c();
        }
        if !self.pending.is_empty() {
            return self.answer(key);
        }
        match key.code {
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.input.is_empty() {
                    return Some(self.leave());
                }
                self.input.clear();
            }
            KeyCode::Esc => {
                self.disable_exit();
                if self.running {
                    return Some(UiCommand::Interrupt);
                }
                self.input.clear();
            }
            KeyCode::Enter => return self.submit(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up | KeyCode::PageUp => {
                self.scroll_back = self.scroll_back.saturating_add(SCROLL_STEP);
            }
            KeyCode::Down | KeyCode::PageDown => {
                self.scroll_back = self.scroll_back.saturating_sub(SCROLL_STEP);
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.disable_exit();
                self.input.insert(ch);
            }
            _ => {}
        }
        None
    }

    fn ctrl_c(&mut self) -> Option<UiCommand> {
        match self.exit {
            ExitState::Armed => Some(self.leave()),
            ExitState::Idle => {
                self.exit = ExitState::Armed;
                None
            }
            ExitState::Leaving => None,
        }
    }

    fn disable_exit(&mut self) {
        if self.exit == ExitState::Armed {
            self.exit = ExitState::Idle;
        }
    }

    fn leave(&mut self) -> UiCommand {
        self.exit = ExitState::Leaving;
        while let Some(approval) = self.pending.pop_front() {
            let _ = approval.responder.send(Decision::Deny);
        }
        UiCommand::Exit
    }

    fn submit(&mut self) -> Option<UiCommand> {
        if self.running {
            return None;
        }
        let text = self.input.take();
        match text.trim() {
            "" => None,
            "/exit" | "/quit" => Some(self.leave()),
            "/help" => {
                self.entries.push(Entry::Notice(
                    "commands: /exit, /quit; Esc interrupts; PgUp/PgDn scroll".to_owned(),
                ));
                None
            }
            prompt => {
                self.disable_exit();
                self.scroll_back = 0;
                self.entries.push(Entry::User(prompt.to_owned()));
                self.streaming = None;
                self.streamed = false;
                self.running = true;
                Some(UiCommand::Submit(prompt.to_owned()))
            }
        }
    }

    fn answer(&mut self, key: KeyEvent) -> Option<UiCommand> {
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') => Decision::Once,
            KeyCode::Char('s' | 'S') => Decision::Session,
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Decision::Deny,
            _ => return None,
        };
        if let Some(approval) = self.pending.pop_front() {
            let _ = approval.responder.send(decision);
        }
        None
    }

    fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
        self.render_header(frame, rows[0]);
        self.render_transcript(frame, rows[1]);
        self.render_status(frame, rows[2]);
        self.render_input(frame, rows[3]);
        if let Some(approval) = self.pending.front() {
            Self::render_approval(frame, frame.area(), approval);
        }
    }

    fn render_header(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let bar = Style::new()
            .bg(Color::DarkGray)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD);
        let left = Line::from(vec![
            Span::styled(" Agnes ", bar),
            Span::styled(format!("· {}", self.model), Style::new().fg(Color::White)),
        ]);
        frame.render_widget(Paragraph::new(left).style(bar), area);
        let tokens = if self.input_tokens > 0 {
            format!("{} in tok ", self.input_tokens)
        } else {
            String::new()
        };
        frame.render_widget(
            Paragraph::new(Span::styled(tokens, Style::new().fg(Color::Gray)))
                .alignment(Alignment::Right)
                .style(bar),
            area,
        );
    }

    fn render_transcript(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let paragraph =
            Paragraph::new(Text::from(self.transcript_lines())).wrap(Wrap { trim: false });
        let total = paragraph.line_count(area.width);
        let view = usize::from(area.height);
        let bottom = total.saturating_sub(view);
        let back = usize::from(self.scroll_back).min(bottom);
        let scroll = bottom - back;
        frame.render_widget(
            paragraph.scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
            area,
        );
    }

    fn render_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let (text, style) = match self.exit {
            ExitState::Armed => (
                "press Ctrl-C again to exit".to_owned(),
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ),
            _ if self.running => (
                "running · Esc interrupt · Ctrl-C twice to exit".to_owned(),
                Style::new().fg(Color::DarkGray),
            ),
            _ => (
                "Enter send · /help · PgUp/PgDn scroll · Ctrl-C twice to exit".to_owned(),
                Style::new().fg(Color::DarkGray),
            ),
        };
        frame.render_widget(Paragraph::new(text).style(style), area);
    }

    fn render_input(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let prefix = 2_usize;
        let width = usize::from(area.width).max(1);
        let cursor = prefix + self.input.cursor_column();
        let skip = cursor.saturating_sub(width.saturating_sub(1));
        let (text, cursor_in_view) = self.input.view_from(skip);
        let line = Line::from(vec![
            Span::styled(
                "> ",
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::raw(text),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        if self.pending.is_empty() && self.exit != ExitState::Leaving {
            let column = prefix + cursor_in_view;
            if let Ok(column) = u16::try_from(column)
                && let Some(x) = area.x.checked_add(column)
                && x < area.x.saturating_add(area.width)
            {
                frame.set_cursor_position((x, area.y));
            }
        }
    }

    fn transcript_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            let (prefix, style, text) = match entry {
                Entry::User(text) => (
                    "> ",
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    text,
                ),
                Entry::Assistant(text) => ("  ", Style::new(), text),
                Entry::Tool(text) => ("", Style::new().fg(Color::Yellow), text),
                Entry::Notice(text) => ("", Style::new().fg(Color::DarkGray), text),
                Entry::Error(text) => ("", Style::new().fg(Color::Red), text),
            };
            for (index, part) in text.split('\n').enumerate() {
                let mut spans = Vec::new();
                if index == 0 {
                    spans.push(Span::styled(prefix.to_owned(), style));
                }
                spans.push(Span::styled(part.to_owned(), style));
                lines.push(Line::from(spans));
            }
        }
        lines
    }

    fn render_approval(frame: &mut ratatui::Frame<'_>, area: Rect, approval: &Approval) {
        let popup = centered_rect(area, 76, 60);
        frame.render_widget(Clear, popup);
        let access = match approval.view.access {
            ToolAccess::ReadOnly => "read-only",
            _ => "mutating",
        };
        let title = format!(" {} · {access} ", approval.view.tool);
        let block = Block::default()
            .title(title)
            .title_alignment(Alignment::Center)
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Yellow));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

        let text = Text::from(
            approval
                .view
                .body
                .split('\n')
                .map(|line| Line::from(line.to_owned()))
                .collect::<Vec<_>>(),
        );
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let total = paragraph.line_count(rows[0].width);
        let scroll = total.saturating_sub(usize::from(rows[0].height));
        frame.render_widget(
            paragraph.scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
            rows[0],
        );
        let hints = Line::from(vec![
            Span::styled("[y]", Style::new().fg(Color::Green)),
            Span::raw(" once  "),
            Span::styled("[s]", Style::new().fg(Color::Green)),
            Span::raw(" session  "),
            Span::styled("[n]", Style::new().fg(Color::Red)),
            Span::raw(" deny"),
        ]);
        frame.render_widget(
            Paragraph::new(hints)
                .alignment(Alignment::Center)
                .style(Style::new().fg(Color::Gray)),
            rows[1],
        );
    }
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let width = area.width.saturating_mul(percent_x) / 100;
    let height = area.height.saturating_mul(percent_y) / 100;
    let width = width.max(20).min(area.width);
    let height = height.max(5).min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use agnes_agent::{AgentEvent, StopReason, Text, ToolAccess, TurnResult, Usage};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::oneshot;

    use super::{App, Decision, Entry, UiCommand, UiEvent};
    use crate::policy::ApprovalView;

    fn finished(text: &str) -> UiEvent {
        UiEvent::Finished(TurnResult {
            final_text: Text::from(text),
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typing(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
    }

    fn approval() -> ApprovalView {
        ApprovalView {
            tool: "Bash".to_owned(),
            access: ToolAccess::Mutating,
            body: "tool: Bash (mutating)".to_owned(),
        }
    }

    #[test]
    fn enter_submits_the_typed_prompt() {
        let mut app = App::new("mock".to_owned());
        typing(&mut app, "hi");
        let command = app.on_key(key(KeyCode::Enter));
        assert!(matches!(command, Some(UiCommand::Submit(ref text)) if text == "hi"));
        assert!(matches!(app.entries[0], Entry::User(ref text) if text == "hi"));
        assert!(app.running);
    }

    #[test]
    fn enter_while_a_turn_runs_is_ignored() {
        let mut app = App::new("mock".to_owned());
        typing(&mut app, "hi");
        app.on_key(key(KeyCode::Enter));
        typing(&mut app, "more");
        assert!(app.on_key(key(KeyCode::Enter)).is_none());
        assert!(app.running);
    }

    #[test]
    fn escape_interrupts_the_running_turn() {
        let mut app = App::new("mock".to_owned());
        typing(&mut app, "hi");
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(
            app.on_key(key(KeyCode::Esc)),
            Some(UiCommand::Interrupt)
        ));
    }

    #[test]
    fn escape_clears_an_idle_input() {
        let mut app = App::new("mock".to_owned());
        typing(&mut app, "hi");
        assert!(app.on_key(key(KeyCode::Esc)).is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn a_second_ctrl_c_exits() {
        let mut app = App::new("mock".to_owned());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.on_key(ctrl_c).is_none());
        assert!(matches!(app.on_key(ctrl_c), Some(UiCommand::Exit)));
    }

    #[tokio::test]
    async fn typing_answers_the_question_instead_of_the_input() {
        let mut app = App::new("mock".to_owned());
        let (responder, answer) = oneshot::channel();
        app.apply(UiEvent::Approval {
            view: approval(),
            responder,
        });
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(answer.await.unwrap(), Decision::Once);
        assert!(app.pending.is_empty());
        assert!(app.input.is_empty());
    }

    #[tokio::test]
    async fn escape_denies_the_question() {
        let mut app = App::new("mock".to_owned());
        let (responder, answer) = oneshot::channel();
        app.apply(UiEvent::Approval {
            view: approval(),
            responder,
        });
        app.on_key(key(KeyCode::Esc));
        assert_eq!(answer.await.unwrap(), Decision::Deny);
    }

    #[tokio::test]
    async fn the_end_of_a_cancelled_turn_denies_leftover_questions() {
        let mut app = App::new("mock".to_owned());
        let (responder, answer) = oneshot::channel();
        app.apply(UiEvent::Approval {
            view: approval(),
            responder,
        });
        app.apply(UiEvent::TurnEnded);
        assert_eq!(answer.await.unwrap(), Decision::Deny);
        assert!(app.pending.is_empty());
    }

    #[test]
    fn the_final_result_is_not_duplicated_after_a_stream() {
        let mut app = App::new("mock".to_owned());
        app.apply(UiEvent::Agent(AgentEvent::AssistantDelta {
            text: Text::from("hel"),
        }));
        app.apply(UiEvent::Agent(AgentEvent::AssistantDelta {
            text: Text::from("lo"),
        }));
        app.apply(finished("hello"));
        assert_eq!(app.entries.len(), 1);
        assert!(matches!(app.entries[0], Entry::Assistant(ref text) if text == "hello"));
    }

    #[test]
    fn a_result_without_deltas_is_shown() {
        let mut app = App::new("mock".to_owned());
        app.apply(finished("hello"));
        assert!(matches!(app.entries[0], Entry::Assistant(ref text) if text == "hello"));
    }

    #[test]
    fn a_terminal_failure_is_shown_as_an_error() {
        let mut app = App::new("mock".to_owned());
        app.apply(UiEvent::Failed("provider error".to_owned()));
        assert!(
            matches!(app.entries[0], Entry::Error(ref text) if text == "error: provider error")
        );
    }
}
