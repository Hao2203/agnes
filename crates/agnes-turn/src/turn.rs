//! One turn's execution state, lifecycle, and provider/tool loop.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agnes_history::{AbortCategory, DownstreamEvent, Event, History, Seq};
use agnes_message::{ContentBlock, Message, Prompt, Role, Text, ToolId, ToolName};
use agnes_provider::{
    CompletionRequest, CompletionResponse, ModelId, Provider, ProviderError, StopReason,
    StreamEvent, SystemBlock, Usage,
};
use agnes_runtime::RequestContext;
use agnes_tool::{AuthorizeError, ToolRegistry};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::clock::ActiveClock;
use crate::error::StructuredOutputError;
use crate::policy::{MaterializeRequest, Trigger, under_pressure};
use crate::settings::TurnSettings;
use crate::stream::TurnStream;
use crate::{AgentEvent, Materialized, TurnError, TurnSession};

const CACHE_SYSTEM_AFTER_BYTES: usize = 2_000;

/// Inputs shared by the outer and inner turn methods.
#[derive(Clone, Copy)]
pub(crate) struct TurnInput<'a> {
    pub(crate) system: Option<&'a Prompt>,
    pub(crate) prompt: &'a Prompt,
    pub(crate) output_schema: Option<&'a Value>,
}

/// Per-turn runtime state shared by the execution steps.
struct TurnRuntime<'a> {
    context: &'a RequestContext,
    clock: ActiveClock,
    deadline: Option<Duration>,
    sink: EventSink,
}

impl TurnRuntime<'_> {
    async fn emit(&self, event: AgentEvent) {
        self.sink.send(event).await;
    }

    /// One deadline expressed in wall clock for the policy capabilities.
    ///
    /// Policy work runs on the wall clock; consumer pauses are not excluded.
    fn policy_deadline(&self) -> Option<Instant> {
        self.deadline
            .map(|deadline| self.clock.wall_instant(deadline))
    }

    async fn guard<T>(&self, future: impl Future<Output = T>) -> Result<T, Interrupt> {
        tokio::select! {
            biased;
            () = self.context.cancellation().cancelled() => Err(Interrupt::Cancelled),
            result = async {
                match self.deadline {
                    Some(deadline) => match crate::clock::active_timeout_at(
                        &self.clock,
                        deadline,
                        future,
                    )
                    .await
                    {
                        Ok(value) => Ok(value),
                        Err(_) => Err(Interrupt::Deadline),
                    },
                    None => Ok(future.await),
                }
            } => result,
        }
    }
}

#[derive(Clone)]
struct EventSink {
    sender: Option<mpsc::Sender<AgentEvent>>,
}

impl EventSink {
    fn none() -> Self {
        Self { sender: None }
    }

    async fn send(&self, event: AgentEvent) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(event).await;
        }
    }
}

/// Why a guarded wait ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interrupt {
    Cancelled,
    Deadline,
}

fn interrupt_error(interrupt: Interrupt, usage: Usage) -> TurnError {
    match interrupt {
        Interrupt::Cancelled => TurnError::Cancelled { usage },
        Interrupt::Deadline => TurnError::DeadlineExceeded { usage },
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Shortens a tool result at a character boundary and marks it as truncated.
fn truncate_tool_output(text: &str, limit: usize) -> (Text, bool) {
    if text.len() <= limit {
        return (Text::from(text), false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    (
        Text::from(format!(
            "{}\n\n[tool output truncated: {omitted} of {} bytes omitted]",
            &text[..end],
            text.len()
        )),
        true,
    )
}

fn text_of(content: &[ContentBlock]) -> Text {
    let mut buffer = String::new();
    for block in content {
        if let ContentBlock::Text { text } = block {
            buffer.push_str(text.as_str());
        }
    }
    Text::from(buffer)
}

fn abort_category(error: &TurnError) -> AbortCategory {
    match error {
        TurnError::Provider { .. } => AbortCategory::Provider,
        TurnError::Stalled { .. } | TurnError::DeadlineExceeded { .. } => {
            AbortCategory::DeadlineExceeded
        }
        TurnError::TooManyIterations { .. } => AbortCategory::TooManyIterations,
        TurnError::Truncated { .. } | TurnError::BudgetExceeded { .. } => {
            AbortCategory::BudgetExceeded
        }
        TurnError::Cancelled { .. } => AbortCategory::Cancelled,
        TurnError::Store { .. } | TurnError::Context { .. } | TurnError::Incomplete { .. } => {
            AbortCategory::Internal
        }
    }
}

pub(crate) async fn run<P>(
    engine: &TurnEngine,
    provider: &P,
    tools: &ToolRegistry,
    session: &mut TurnSession,
    context: &RequestContext,
    input: TurnInput<'_>,
) -> Result<TurnResult, TurnError>
where
    P: Provider + ?Sized,
{
    let clock = ActiveClock::new();
    let deadline = effective_active_deadline(engine, context, &clock);
    let rt = TurnRuntime {
        context,
        clock,
        deadline,
        sink: EventSink::none(),
    };
    drive(engine, provider, tools, session, rt, input).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "the stream entry point takes owned components plus the borrowed call"
)]
pub(crate) fn run_stream<'a>(
    engine: TurnEngine,
    provider: std::sync::Arc<dyn Provider>,
    tools: ToolRegistry,
    session: &'a mut TurnSession,
    context: &'a RequestContext,
    system: Option<Prompt>,
    prompt: Prompt,
    output_schema: Option<Value>,
) -> TurnStream<'a> {
    let clock = ActiveClock::new();
    let clock_engine = clock.clone();
    let (sender, rx) = mpsc::channel(32);
    let future = async move {
        let sink = EventSink {
            sender: Some(sender),
        };
        let deadline = effective_active_deadline(&engine, context, &clock_engine);
        let rt = TurnRuntime {
            context,
            clock: clock_engine,
            deadline,
            sink,
        };
        let input = TurnInput {
            system: system.as_ref(),
            prompt: &prompt,
            output_schema: output_schema.as_ref(),
        };
        drive(&engine, provider.as_ref(), &tools, session, rt, input).await
    };
    crate::stream::boxed_stream(future, rx, clock)
}

async fn drive<P>(
    engine: &TurnEngine,
    provider: &P,
    tools: &ToolRegistry,
    session: &mut TurnSession,
    rt: TurnRuntime<'_>,
    input: TurnInput<'_>,
) -> Result<TurnResult, TurnError>
where
    P: Provider + ?Sized,
{
    recover_if_needed(engine, session).await?;
    let mut execution = TurnExecution::new(engine, provider, session, rt, input);
    let result = execution.run_observed(provider, tools).await;
    if result.is_ok() {
        execution.commit();
    }
    result
}

async fn recover_if_needed(
    engine: &TurnEngine,
    session: &mut TurnSession,
) -> Result<(), TurnError> {
    let latest = session
        .latest_seq()
        .await
        .map_err(|source| TurnError::Store {
            source,
            usage: Usage::default(),
        })?;
    let materialized = session.history().materialized_through();
    let behind = materialized.is_none_or(|through| latest > through);
    if behind {
        let policy = engine.settings().history_policy().clone();
        session
            .reload(&policy)
            .await
            .map_err(|source| TurnError::Context {
                source,
                usage: Usage::default(),
            })?;
    }
    Ok(())
}

fn effective_active_deadline(
    engine: &TurnEngine,
    context: &RequestContext,
    clock: &ActiveClock,
) -> Option<Duration> {
    let context_remaining = context
        .deadline()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()));
    let turn_remaining = engine.settings().turn_timeout();
    let budget = match (context_remaining, turn_remaining) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    budget.map(|budget| clock.deadline_after(budget))
}

struct TurnExecution<'a> {
    engine: &'a TurnEngine,
    session: &'a mut TurnSession,
    snapshot: Option<(History, Option<u64>)>,
    rt: TurnRuntime<'a>,
    input: TurnInput<'a>,
    turn_start: Seq,
    model: ModelId,
    records: Vec<ToolCallRecord>,
    usage: Usage,
    tool_calls: usize,
    round: usize,
    request_index: u32,
    finished: bool,
}

impl<'a> TurnExecution<'a> {
    fn new<P>(
        engine: &'a TurnEngine,
        provider: &P,
        session: &'a mut TurnSession,
        rt: TurnRuntime<'a>,
        input: TurnInput<'a>,
    ) -> Self
    where
        P: Provider + ?Sized,
    {
        let snapshot = Some((session.history().clone(), session.last_input_tokens()));
        let model = engine
            .model
            .clone()
            .unwrap_or_else(|| provider.model().clone());
        Self {
            engine,
            session,
            snapshot,
            rt,
            input,
            turn_start: Seq::ZERO,
            model,
            records: Vec::new(),
            usage: Usage::default(),
            tool_calls: 0,
            round: 0,
            request_index: 0,
            finished: false,
        }
    }

    fn commit(&mut self) {
        self.snapshot = None;
    }

    async fn run_observed<P>(
        &mut self,
        provider: &P,
        tools: &ToolRegistry,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        let turn_start = self
            .session
            .append(Event::TurnStarted)
            .await
            .map_err(|source| TurnError::Store {
                source,
                usage: Usage::default(),
            })?;
        self.turn_start = turn_start;
        let result = self.run_inner(provider, tools).await;
        if let Err(error) = &result {
            // A failed turn must not leave a partial conversation behind.
            // The read model is restored by `TurnExecution`'s drop; tool side
            // effects are not undone. If `TurnFinished` was already written,
            // the turn is in the log and an abort fact would be ignored by
            // replay, so leave the log alone and let `resume`/`reload`
            // reconcile (the final flush is the uncertain boundary).
            if !self.finished {
                let _ = self
                    .session
                    .append(Event::TurnAborted {
                        turn_start,
                        category: Some(abort_category(error)),
                        reason: Some(Text::from(format!("{error:?}"))),
                    })
                    .await;
                let _ = self.session.flush().await;
            }
        }
        result
    }

    async fn run_inner<P>(
        &mut self,
        provider: &P,
        tools: &ToolRegistry,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.start_turn().await?;

        loop {
            if let Some(limit) = self.engine.max_iterations()
                && self.round >= limit
            {
                return Err(TurnError::TooManyIterations {
                    limit,
                    usage: self.usage,
                });
            }
            self.round += 1;
            let response = self.complete_round(provider, tools).await?;
            self.request_index = self.request_index.saturating_add(1);
            self.usage += response.usage;
            self.engine.check_token_budget(self.usage)?;
            let response_usage = response.usage;
            self.rt
                .emit(AgentEvent::Usage {
                    usage: response_usage,
                })
                .await;
            let final_text = text_of(&response.content);
            let calls: Vec<ToolCall> = response
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => Some(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    }),
                    _ => None,
                })
                .collect();
            self.session
                .append(Event::AssistantMessage(Message {
                    role: Role::Assistant,
                    content: response.content,
                }))
                .await
                .map_err(|source| TurnError::Store {
                    source,
                    usage: self.usage,
                })?;
            self.session.record_usage(response_usage);
            self.append_usage(response_usage, self.usage).await?;

            if calls.is_empty() {
                // A plain-text answer cut off by the budget is a failed turn;
                // an empty or partial string would look like a real answer.
                // Structured turns report truncation through
                // `TurnResult::parse` instead.
                if self.input.output_schema.is_none()
                    && response.stop_reason == StopReason::MaxTokens
                {
                    return Err(TurnError::Truncated { usage: self.usage });
                }
                return self.finish_turn(final_text, response.stop_reason).await;
            }

            let (result_blocks, call_records) =
                self.execute_calls(tools, calls, self.usage).await?;
            self.records.extend(call_records);
            self.session
                .append(Event::ToolResult(Message {
                    role: Role::User,
                    content: result_blocks,
                }))
                .await
                .map_err(|source| TurnError::Store {
                    source,
                    usage: self.usage,
                })?;

            if let Some(limit) = self.engine.max_iterations()
                && self.round >= limit
            {
                return Err(TurnError::TooManyIterations {
                    limit,
                    usage: self.usage,
                });
            }
            let trigger = if self.engine.under_pressure(self.session.last_input_tokens()) {
                Trigger::BudgetPressure
            } else {
                Trigger::BeforeRequest
            };
            self.materialize_for_request(trigger).await?;
        }
    }

    async fn start_turn(&mut self) -> Result<(), TurnError> {
        self.session
            .append(Event::UserMessage(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: self.input.prompt.clone().into(),
                }],
            }))
            .await
            .map_err(|source| TurnError::Store {
                source,
                usage: Usage::default(),
            })?;
        self.materialize_for_request(Trigger::TurnStart).await
    }

    fn interrupted(&self) -> Option<Interrupt> {
        if self.rt.context.cancellation().is_cancelled() {
            return Some(Interrupt::Cancelled);
        }
        if self
            .rt
            .deadline
            .is_some_and(|deadline| self.rt.clock.active_elapsed() >= deadline)
        {
            return Some(Interrupt::Deadline);
        }
        None
    }

    async fn materialize_for_request(&mut self, trigger: Trigger) -> Result<(), TurnError> {
        if let Some(interrupt) = self.interrupted() {
            return Err(interrupt_error(interrupt, self.usage));
        }
        let model = self.model.clone();
        let last_input_tokens = self.session.last_input_tokens();
        let request = MaterializeRequest {
            trigger,
            turn_start: self.turn_start,
            request_index: self.request_index,
            model: model.as_str(),
            max_output_tokens: self.engine.max_tokens(),
            context_budget: self.engine.context_budget(),
            last_input_tokens,
            context_window: self.engine.context_window(),
        };
        let policy = self.engine.settings().history_policy().clone();
        let summarizer = self.engine.settings().summarizer().cloned();
        let materialized = self
            .session
            .materialize(
                &policy,
                summarizer.as_ref(),
                request,
                self.rt.context,
                self.rt.policy_deadline(),
            )
            .await
            .map_err(|source| TurnError::Context {
                source,
                usage: self.usage,
            })?;
        self.apply_materialized(materialized, trigger).await
    }

    async fn append_usage(&mut self, usage: Usage, accumulated: Usage) -> Result<(), TurnError> {
        let model = self.model.clone();
        let payload = json!({
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "model": model.as_str(),
        });
        self.session
            .append(Event::Downstream(DownstreamEvent {
                kind: Text::from(crate::downstream::USAGE_KIND),
                payload,
            }))
            .await
            .map_err(|source| TurnError::Store {
                source,
                usage: accumulated,
            })?;
        Ok(())
    }

    async fn apply_materialized(
        &mut self,
        materialized: Option<Materialized>,
        trigger: Trigger,
    ) -> Result<(), TurnError> {
        let Some(materialized) = materialized else {
            return Ok(());
        };
        self.usage += materialized.usage;
        self.engine.check_token_budget(self.usage)?;
        if materialized.usage != Usage::default() {
            self.rt
                .emit(AgentEvent::Usage {
                    usage: materialized.usage,
                })
                .await;
            self.append_usage(materialized.usage, self.usage).await?;
        }
        if materialized.appended > 0 || !materialized.superseded.is_empty() {
            self.rt
                .emit(AgentEvent::CompactionStarted {
                    trigger,
                    turn_start: self.turn_start,
                })
                .await;
            self.rt
                .emit(AgentEvent::CompactionFinished {
                    superseded: materialized.superseded,
                    summarized_through: materialized.summarized_through,
                    usage: materialized.usage,
                })
                .await;
        }
        Ok(())
    }

    async fn complete_round<P>(
        &mut self,
        provider: &P,
        tools: &ToolRegistry,
    ) -> Result<CompletionResponse, TurnError>
    where
        P: Provider + ?Sized,
    {
        let system_block = self.input.system.map(|prompt| {
            let text = prompt.as_str();
            if text.len() >= CACHE_SYSTEM_AFTER_BYTES {
                SystemBlock::cached(text)
            } else {
                SystemBlock::new(text)
            }
        });
        let system_blocks: &[SystemBlock<'_>] = match &system_block {
            Some(block) => std::slice::from_ref(block),
            None => &[],
        };
        let request = CompletionRequest {
            model: self.engine.model.as_ref(),
            system: system_blocks,
            messages: self.session.history().context(),
            tools: tools.specs(),
            max_tokens: self.engine.max_tokens(),
            output_schema: self.input.output_schema,
        };
        Self::complete(self.engine, &self.rt, provider, request, self.usage).await
    }

    async fn complete<P>(
        engine: &TurnEngine,
        rt: &TurnRuntime<'_>,
        provider: &P,
        request: CompletionRequest<'_>,
        usage: Usage,
    ) -> Result<CompletionResponse, TurnError>
    where
        P: Provider + ?Sized,
    {
        use futures_util::StreamExt;

        // The timer also covers the initial request: backends that open the
        // response inside `complete_stream` would otherwise stall unobserved.
        let open = async {
            let opened = match engine.stall_timeout() {
                Some(timeout) => crate::clock::active_timeout(
                    &rt.clock,
                    timeout,
                    provider.complete_stream(request),
                )
                .await
                .map_err(|_| stalled_after(timeout, usage))?,
                None => provider.complete_stream(request).await,
            };
            opened.map_err(|source| TurnError::Provider { source, usage })
        };
        let mut events = match rt.guard(open).await {
            Ok(opened) => opened?,
            Err(interrupt) => return Err(interrupt_error(interrupt, usage)),
        };
        loop {
            let next = async {
                let item = match engine.stall_timeout() {
                    Some(timeout) => {
                        crate::clock::active_timeout(&rt.clock, timeout, events.next())
                            .await
                            .map_err(|_| stalled_after(timeout, usage))?
                    }
                    None => events.next().await,
                };
                match item {
                    Some(Ok(event)) => Ok(Some(event)),
                    Some(Err(source)) => Err(TurnError::Provider { source, usage }),
                    None => Ok(None),
                }
            };
            let next = match rt.guard(next).await {
                Ok(next) => next?,
                Err(interrupt) => return Err(interrupt_error(interrupt, usage)),
            };
            let Some(event) = next else {
                return Err(TurnError::Provider {
                    source: ProviderError::Stream {
                        message: Text::from("stream ended without a final response"),
                    },
                    usage,
                });
            };
            match event {
                StreamEvent::Delta(text) => {
                    rt.emit(AgentEvent::AssistantDelta { text }).await;
                }
                StreamEvent::Finished(response) => return Ok(response),
                // `Progress` and any future variant mean the stream is alive,
                // which is all the stall timer needs to know.
                _ => {}
            }
        }
    }

    async fn finish_turn(
        &mut self,
        final_text: Text,
        stop_reason: StopReason,
    ) -> Result<TurnResult, TurnError> {
        let records = std::mem::take(&mut self.records);
        let usage = self.usage;
        self.session
            .append(Event::TurnFinished {
                turn_start: self.turn_start,
            })
            .await
            .map_err(|source| TurnError::Store { source, usage })?;
        // From here on the log may already contain the finish fact; the caller
        // must not append an abort even if the flush below fails.
        self.finished = true;
        self.session
            .flush()
            .await
            .map_err(|source| TurnError::Store { source, usage })?;
        self.rt
            .emit(AgentEvent::TurnFinished {
                stop_reason: stop_reason.clone(),
            })
            .await;
        Ok(TurnResult {
            final_text,
            tool_calls: records,
            stop_reason,
            usage,
        })
    }

    /// Runs the tool calls of one model response, emitting their events.
    ///
    /// A denied or unknown tool becomes an error tool result and the turn
    /// continues. Cancellation and the turn deadline abort the whole turn.
    async fn execute_calls(
        &mut self,
        tools: &ToolRegistry,
        calls: Vec<ToolCall>,
        usage: Usage,
    ) -> Result<(Vec<ContentBlock>, Vec<ToolCallRecord>), TurnError> {
        let mut result_blocks = Vec::with_capacity(calls.len());
        let mut records = Vec::with_capacity(calls.len());
        for call in calls {
            let ToolCall { id, name, input } = call;
            self.rt
                .emit(AgentEvent::ToolStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                })
                .await;
            let (raw_output, is_error) = self.execute(tools, &name, input.clone(), usage).await?;
            let (output, truncated) = truncate_tool_output(
                raw_output.as_str(),
                self.engine.settings().max_tool_result_bytes(),
            );
            self.tool_calls += 1;
            if let Some(limit) = self.engine.settings().turn_budget().max_tool_calls
                && self.tool_calls > limit
            {
                return Err(TurnError::BudgetExceeded {
                    limit: BudgetLimit::ToolCalls,
                    usage,
                });
            }
            self.rt
                .emit(AgentEvent::ToolFinished {
                    id: id.clone(),
                    name: name.clone(),
                    output: output.clone(),
                    is_error,
                })
                .await;
            records.push(ToolCallRecord {
                name,
                input,
                output: output.clone(),
                is_error,
                truncated,
            });
            result_blocks.push(ContentBlock::ToolResult {
                tool_use_id: id,
                content: output,
                is_error,
            });
        }
        Ok((result_blocks, records))
    }

    async fn execute(
        &mut self,
        tools: &ToolRegistry,
        name: &ToolName,
        input: Value,
        usage: Usage,
    ) -> Result<(Text, bool), TurnError> {
        let authorized = match self
            .rt
            .guard(tools.authorize(name, &input, self.rt.context))
            .await
        {
            Ok(Ok(call)) => call,
            Ok(Err(AuthorizeError::UnknownTool { .. })) => {
                return Ok((Text::from(format!("unknown tool `{name}`")), true));
            }
            Ok(Err(AuthorizeError::Denied { reason })) => {
                return Ok((Text::from(format!("permission denied: {reason}")), true));
            }
            Ok(Err(error)) => {
                return Ok((Text::from(format!("permission denied: {error}")), true));
            }
            Err(interrupt) => return Err(interrupt_error(interrupt, usage)),
        };
        let rt = &self.rt;
        let clock = rt.clock.clone();
        let tool_timeout = self.engine.settings().tool_timeout();
        let execution = async {
            match tool_timeout {
                Some(timeout) => {
                    match crate::clock::active_timeout(&clock, timeout, authorized.call(rt.context))
                        .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(agnes_tool::ToolError::Timeout {
                            after_ms: duration_millis(timeout),
                        }),
                    }
                }
                None => authorized.call(rt.context).await,
            }
        };
        match self.rt.guard(execution).await {
            Ok(Ok(output)) => Ok((output, false)),
            Ok(Err(error)) => Ok((Text::from(error.to_string()), true)),
            Err(interrupt) => Err(interrupt_error(interrupt, usage)),
        }
    }
}

impl Drop for TurnExecution<'_> {
    fn drop(&mut self) {
        if let Some((history, last_input_tokens)) = self.snapshot.take() {
            self.session.replace_history(history);
            self.session.restore_last_input_tokens(last_input_tokens);
        }
    }
}

fn stalled_after(timeout: Duration, usage: Usage) -> TurnError {
    TurnError::Stalled {
        after_ms: duration_millis(timeout),
        usage,
    }
}

/// Default cap on model round trips inside one turn.
///
/// Claude Code's `--max-turns` has no limit by default, so neither does the
/// engine; hosts that need a guard set one with
/// [`TurnSettingsBuilder::with_max_iterations`](crate::TurnSettingsBuilder::with_max_iterations).
pub const DEFAULT_MAX_ITERATIONS: Option<usize> = None;

/// Default cap on one tool result, in bytes.
///
/// A larger result is truncated at a character boundary before it is emitted,
/// recorded, or written to the log.
pub const DEFAULT_MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// Token and tool-call limits for one turn.
///
/// Both limits are optional and independent. A turn that exceeds either fails
/// with [`TurnError::BudgetExceeded`] and is rolled back like any other failed
/// turn. Tool side effects are not undone.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnBudget {
    /// Combined input and output tokens the whole turn may consume.
    pub max_total_tokens: Option<u64>,
    /// Number of tool calls the whole turn may make.
    pub max_tool_calls: Option<usize>,
}

/// Which turn budget was exhausted.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetLimit {
    /// [`TurnBudget::max_total_tokens`].
    Tokens,
    /// [`TurnBudget::max_tool_calls`].
    ToolCalls,
}

impl fmt::Display for BudgetLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tokens => formatter.write_str("tokens"),
            Self::ToolCalls => formatter.write_str("tool calls"),
        }
    }
}

/// One tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Identifier assigned by the provider.
    pub id: ToolId,
    /// Name of the requested tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
}

/// The recorded outcome of one tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolCallRecord {
    /// Name of the invoked tool.
    pub name: ToolName,
    /// Arguments supplied by the model.
    pub input: Value,
    /// What the tool returned, or the error it reported.
    pub output: Text,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Whether `output` was shortened to fit the tool-result cap.
    pub truncated: bool,
}

/// The outcome of one full turn.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnResult {
    /// Text produced by the final model response.
    pub final_text: Text,
    /// Every tool invocation made during the turn, in order.
    pub tool_calls: Vec<ToolCallRecord>,
    /// Why the final response stopped.
    pub stop_reason: StopReason,
    /// Token usage summed over every provider round trip in the turn.
    pub usage: Usage,
}

impl fmt::Display for TurnResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.final_text.as_str())
    }
}

impl TurnResult {
    /// Parses the final response text as JSON into `T`.
    ///
    /// # Errors
    ///
    /// Returns [`StructuredOutputError::Refused`] or
    /// [`StructuredOutputError::Truncated`] when the stop reason means the
    /// output cannot match the schema, and
    /// [`StructuredOutputError::InvalidJson`] when the text cannot be decoded.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, StructuredOutputError> {
        match self.stop_reason {
            StopReason::Refusal => return Err(StructuredOutputError::Refused),
            StopReason::MaxTokens => return Err(StructuredOutputError::Truncated),
            _ => {}
        }
        serde_json::from_str(self.final_text.as_str())
            .map_err(|source| StructuredOutputError::InvalidJson { source })
    }
}

/// Runs turns against a provider with validated runtime settings.
#[derive(Clone)]
pub struct TurnEngine {
    settings: TurnSettings,
    model: Option<ModelId>,
}

impl fmt::Debug for TurnEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnEngine")
            .field("settings", &self.settings)
            .field("model", &self.model)
            .finish()
    }
}

impl TurnEngine {
    /// Creates an engine from validated settings.
    #[must_use]
    pub fn new(settings: TurnSettings) -> Self {
        Self {
            settings,
            model: None,
        }
    }

    /// The runtime settings this engine was created with.
    #[must_use]
    pub fn settings(&self) -> &TurnSettings {
        &self.settings
    }

    /// Uses `model` for every request instead of the provider's own model.
    ///
    /// `None` clears the override.
    #[must_use]
    pub fn with_model(mut self, model: Option<ModelId>) -> Self {
        self.model = model;
        self
    }

    /// The earliest instant at which the turn must stop.
    ///
    /// Combines the caller's deadline with this engine's turn timeout.
    #[must_use]
    pub fn effective_deadline(&self, context: &RequestContext) -> Option<std::time::Instant> {
        let turn_deadline = self
            .settings
            .turn_timeout()
            .and_then(|timeout| std::time::Instant::now().checked_add(timeout));
        match (context.deadline(), turn_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
            (None, None) => None,
        }
    }

    fn check_token_budget(&self, usage: Usage) -> Result<(), TurnError> {
        let Some(limit) = self.settings.turn_budget().max_total_tokens else {
            return Ok(());
        };
        let total = u64::from(usage.input_tokens) + u64::from(usage.output_tokens);
        if total > limit {
            return Err(TurnError::BudgetExceeded {
                limit: BudgetLimit::Tokens,
                usage,
            });
        }
        Ok(())
    }

    /// The effective input-token budget, if one is configured.
    #[must_use]
    pub fn context_budget(&self) -> Option<u64> {
        self.settings.context_budget().or_else(|| {
            self.settings
                .context_window()
                .map(|window| window.saturating_sub(u64::from(self.max_tokens())))
        })
    }

    /// The model context window, if one is configured.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        self.settings.context_window()
    }

    pub(crate) fn under_pressure(&self, last_input_tokens: Option<u64>) -> bool {
        under_pressure(
            self.settings.context_budget(),
            self.settings.context_window(),
            self.max_tokens(),
            last_input_tokens,
        )
    }

    /// The per-response output token budget.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.settings().max_output()
    }

    /// The round-trip cap, or `None` when the turn may run until the model
    /// answers.
    #[must_use]
    pub fn max_iterations(&self) -> Option<usize> {
        self.settings().max_iterations()
    }

    /// The maximum gap between provider events, if one is enforced.
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.settings().stall_timeout()
    }

    /// Runs one turn, appending every fact to `session`'s event log.
    ///
    /// The loop stops when the model answers without requesting tools, when
    /// the provider fails, or after the configured iteration cap. There is no
    /// cap by default.
    ///
    /// `context` carries tracing, deadlines, cancellation, and host extensions.
    /// Tools, approval policies, observers, and context policies all receive
    /// the same value.
    ///
    /// # Errors
    ///
    /// Returns [`TurnError::Provider`] when the backend fails,
    /// [`TurnError::Stalled`] when a streamed response stops making progress,
    /// [`TurnError::TooManyIterations`] when the model keeps calling tools
    /// without producing a final answer, [`TurnError::Store`] when the event
    /// log cannot be written, and [`TurnError::Context`] when the history
    /// policy cannot materialize the read model.
    pub async fn run<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        session: &mut TurnSession,
        context: &RequestContext,
        system: Option<&Prompt>,
        prompt: &Prompt,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        self.run_with_schema(provider, tools, session, context, system, prompt, None)
            .await
    }

    /// Runs one turn and, when `output_schema` is set, asks the provider to
    /// constrain the final response to that JSON Schema.
    ///
    /// The schema is sent with every request in the tool loop, so intermediate
    /// tool calls stay available while the final answer remains constrained.
    ///
    /// # Errors
    ///
    /// Same as [`TurnEngine::run`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the turn API threads the request context, system prompt, and output schema explicitly"
    )]
    pub async fn run_with_schema<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        session: &mut TurnSession,
        context: &RequestContext,
        system: Option<&Prompt>,
        prompt: &Prompt,
        output_schema: Option<&Value>,
    ) -> Result<TurnResult, TurnError>
    where
        P: Provider + ?Sized,
    {
        run(
            self,
            provider,
            tools,
            session,
            context,
            TurnInput {
                system,
                prompt,
                output_schema,
            },
        )
        .await
    }

    /// Runs one turn and returns its event stream.
    ///
    /// The returned stream borrows only the session and context, never the
    /// engine or provider, so callers may drop the service handle while the
    /// stream is alive.
    #[expect(
        clippy::too_many_arguments,
        reason = "the stream entry point takes owned components plus the borrowed call"
    )]
    pub fn run_stream<'a>(
        self,
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        session: &'a mut TurnSession,
        context: &'a RequestContext,
        system: Option<Prompt>,
        prompt: Prompt,
        output_schema: Option<Value>,
    ) -> TurnStream<'a> {
        run_stream(
            self,
            provider,
            tools,
            session,
            context,
            system,
            prompt,
            output_schema,
        )
    }
}
