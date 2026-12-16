use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agnes_agent::{
    Agent, AgentConfig, AgentEvent, AgentFactory, Cancellation, KernelAgentFactory, Prompt,
    RequestContext, SubagentConfig, SystemOverride, TurnCall, TurnSession,
};
use agnes_provider::{ModelId, Provider, ProviderFactory, Usage};
use futures_util::stream::{self, StreamExt};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast};

use crate::{AgentCallError, AgentStatus, RunLog, WorkflowError, WorkflowEvent, WorkflowLimits};

/// Per-call options for [`WorkflowContext::agent`] and
/// [`WorkflowContext::agent_as`].
#[derive(Debug, Clone, Default)]
pub struct AgentOpts {
    label: Option<String>,
    model: Option<ModelId>,
    system: SystemOverride,
}

impl AgentOpts {
    /// Creates options that inherit the spec's system prompt.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the label shown in events.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Requests a model for this call.
    ///
    /// The run's [`ProviderFactory`] decides whether the request is honored; a
    /// fixed provider ignores it and keeps its own model.
    #[must_use]
    pub fn with_model(mut self, model: ModelId) -> Self {
        self.model = Some(model);
        self
    }

    /// Replaces the base system prompt for this call only.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.system = SystemOverride::Set(prompt);
        self
    }

    /// Removes the base system prompt for this call only.
    #[must_use]
    pub fn without_system_prompt(mut self) -> Self {
        self.system = SystemOverride::Clear;
        self
    }
}

/// Aggregated counters for one workflow run.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStats {
    /// Agent calls that acquired a concurrency slot.
    pub agents_started: u64,
    /// Calls that returned a final answer.
    pub agents_completed: u64,
    /// Calls that started and then failed.
    pub agents_failed: u64,
    /// Calls that ended without a result because the run was cancelled,
    /// whether they were waiting for a slot or already running.
    pub agents_cancelled: u64,
    /// Calls rejected because an agent or token budget was exhausted. Each
    /// rejection also emits [`WorkflowEvent::AgentRejected`].
    pub agents_rejected: u64,
    /// Attempts that failed with a retryable error and were run again.
    pub retries: u64,
    /// Usage reported by provider round trips, including attempts that failed
    /// after reporting usage.
    ///
    /// Calls cancelled before any round trip completed report none, so this is
    /// a lower bound on the tokens the backend actually processed.
    pub usage: Usage,
}

impl RunStats {
    /// Total tokens (input plus output) reported by completed calls.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        u64::from(self.usage.input_tokens) + u64::from(self.usage.output_tokens)
    }
}

/// A shared workflow run.
///
/// Clones share the same provider factory, limits, cancellation flag, event
/// channel, and counters. Deriving a child with [`WorkflowContext::phase`]
/// only changes the phase names attached to events.
#[derive(Clone)]
pub struct WorkflowContext {
    inner: Arc<Inner>,
    phase: Arc<[String]>,
}

struct Inner {
    providers: Arc<dyn ProviderFactory>,
    agents: Arc<dyn AgentFactory>,
    limits: WorkflowLimits,
    semaphore: Arc<Semaphore>,
    cancellation: Cancellation,
    events: broadcast::Sender<WorkflowEvent>,
    run_log: OnceLock<Arc<RunLog>>,
    seq: AtomicU64,
    stats: Mutex<RunStats>,
}

struct Started {
    seq: u64,
    label: String,
    began: Instant,
    _permit: OwnedSemaphorePermit,
}

struct Applied {
    started: Started,
    agent: Agent,
}

impl WorkflowContext {
    /// Creates a run that shares one provider and one agent configuration.
    ///
    /// The fixed provider ignores [`AgentOpts::with_model`].
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, config: AgentConfig, limits: WorkflowLimits) -> Self {
        Self::with_factory(
            Arc::new(provider),
            Arc::new(KernelAgentFactory::new(config)),
            limits,
        )
    }

    /// Creates a run whose providers and subagents are chosen per call.
    ///
    /// [`AgentOpts::with_model`] passes the requested model to `providers`,
    /// and each call builds its subagent through `agents`.
    #[must_use]
    pub fn with_factory(
        providers: Arc<dyn ProviderFactory>,
        agents: Arc<dyn AgentFactory>,
        limits: WorkflowLimits,
    ) -> Self {
        let (events, _receiver) = broadcast::channel(256);
        let permits = limits
            .max_concurrent_agents
            .clamp(1, Semaphore::MAX_PERMITS);
        Self {
            inner: Arc::new(Inner {
                providers,
                agents,
                limits,
                semaphore: Arc::new(Semaphore::new(permits)),
                cancellation: Cancellation::new(),
                events,
                run_log: OnceLock::new(),
                seq: AtomicU64::new(0),
                stats: Mutex::new(RunStats::default()),
            }),
            phase: Arc::from(Vec::<String>::new()),
        }
    }

    /// The configured limits.
    #[must_use]
    pub fn limits(&self) -> &WorkflowLimits {
        &self.inner.limits
    }

    /// A snapshot of the run counters.
    #[must_use]
    pub fn stats(&self) -> RunStats {
        *self.stats_mut()
    }

    /// Subscribes to events emitted from now on.
    ///
    /// The receiver lags and drops the oldest events when it falls more than
    /// the channel capacity behind.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<WorkflowEvent> {
        self.inner.events.subscribe()
    }

    /// Records every event from now on to `log`.
    ///
    /// Only the first attached log is kept; returns `false` when one was
    /// already attached. Losing a log entry never aborts the run, so write
    /// failures are ignored here and surface through [`RunLog::finish`].
    pub fn attach_run_log(&self, log: Arc<RunLog>) -> bool {
        self.inner.run_log.set(log).is_ok()
    }

    /// Emits one event to subscribers and, when attached, the run log.
    fn emit(&self, event: WorkflowEvent) {
        if let Some(log) = self.inner.run_log.get() {
            // A read-only side file must not fail the workflow itself.
            let _ = log.record(&event);
        }
        let _ = self.inner.events.send(event);
    }

    /// Marks the run as cancelled.
    ///
    /// Calls waiting for a concurrency slot fail with
    /// [`AgentCallError::Cancelled`], later calls are rejected, and in-flight
    /// turns are dropped along with their pending provider requests. A tool
    /// that is already running is interrupted and may leave partial side
    /// effects.
    pub fn cancel(&self) {
        self.inner.cancellation.cancel();
    }

    /// Returns `true` once [`WorkflowContext::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancellation.is_cancelled()
    }

    /// Returns a child that attaches `name` to every event it emits.
    ///
    /// Phases nest: calling this on a child appends another name.
    #[must_use]
    pub fn phase(&self, name: impl Into<String>) -> Self {
        let mut names = self.phase.to_vec();
        names.push(name.into());
        Self {
            inner: Arc::clone(&self.inner),
            phase: Arc::from(names),
        }
    }

    /// Emits a [`WorkflowEvent::Log`] with the current phase.
    pub fn log(&self, message: impl Into<String>) {
        self.emit(WorkflowEvent::Log {
            phase: self.phase.to_vec(),
            message: message.into(),
        });
    }

    /// Runs one agent against a fresh history and returns its final text.
    ///
    /// # Errors
    ///
    /// Returns [`AgentCallError::Cancelled`] when the run is cancelled before
    /// or during the call, [`AgentCallError::Workflow`] when a run-wide limit
    /// rejects the call (which also emits [`WorkflowEvent::AgentRejected`]),
    /// [`AgentCallError::Config`] when a per-call system prompt is invalid,
    /// [`AgentCallError::Timeout`] when an attempt exceeded
    /// [`WorkflowLimits::agent_timeout`], and [`AgentCallError::Turn`] when the
    /// provider or the tool loop fails.
    ///
    /// Retryable failures are retried up to [`WorkflowLimits::max_attempts`]
    /// as long as the attempt has not started any tool; once a tool starts,
    /// the failure is returned without retrying because rerunning the turn
    /// could repeat its side effects. When every attempt fails the returned
    /// error is [`AgentCallError::RetriesExhausted`] wrapping the last failure.
    /// Each retry starts from a fresh history.
    pub async fn agent(&self, prompt: Prompt, opts: AgentOpts) -> Result<String, AgentCallError> {
        let Applied { started, agent } = self.begin(opts).await?;
        let cancellation = self.inner.cancellation.clone();
        let turn = move |saw_tool: Arc<AtomicBool>| {
            let agent = agent.clone();
            let prompt = prompt.clone();
            // The attempt timeout is owned by the outer wall-clock timer; the
            // request context carries cancellation only.
            let context = RequestContext::new().with_cancellation(cancellation.clone());
            async move {
                let mut session = TurnSession::in_memory();
                let result = agent
                    .run_turn_to_completion_observed(
                        TurnCall {
                            session: &mut session,
                            context: &context,
                            prompt,
                            output_schema: None,
                        },
                        |event| record_tool_start(&saw_tool, &event),
                    )
                    .await?;
                Ok((result.final_text.to_string(), result.usage))
            }
        };
        self.run_turn(&started, turn).await
    }

    /// Runs one structured agent against a fresh history.
    ///
    /// The parsed value is returned; the turn result and its history stay
    /// inside this call so the next agent starts clean.
    ///
    /// # Errors
    ///
    /// Returns [`AgentCallError::Agent`] for every structured-call failure,
    /// including nested [`agnes_agent::AgentError::Turn`] provider or engine
    /// failures, and
    /// [`AgentCallError::Timeout`] when an attempt exceeds the outer
    /// [`WorkflowLimits::agent_timeout`]. Cancellation, workflow-limit, and
    /// per-call config failures keep the same variants as
    /// [`WorkflowContext::agent`].
    pub async fn agent_as<T>(&self, prompt: Prompt, opts: AgentOpts) -> Result<T, AgentCallError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let Applied { started, agent } = self.begin(opts).await?;
        let cancellation = self.inner.cancellation.clone();
        let turn = move |saw_tool: Arc<AtomicBool>| {
            let agent = agent.clone();
            let prompt = prompt.clone();
            let context = RequestContext::new().with_cancellation(cancellation.clone());
            async move {
                let mut session = TurnSession::in_memory();
                let structured = agent
                    .run_turn_as_observed::<T>(
                        TurnCall {
                            session: &mut session,
                            context: &context,
                            prompt,
                            output_schema: None,
                        },
                        |event| record_tool_start(&saw_tool, &event),
                    )
                    .await?;
                Ok((structured.value, structured.usage))
            }
        };
        self.run_turn(&started, turn).await
    }

    /// Fans `items` out through `run`, returning results in input order.
    ///
    /// At most `concurrency` items are in flight at once, and the run-wide
    /// semaphore applies on top of that bound. A failed item does not cancel
    /// its siblings; its error occupies that item's slot in the result vector.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowError::InvalidConcurrency`] when `concurrency` is
    /// zero and [`WorkflowError::TooManyItems`] when the input exceeds
    /// [`WorkflowLimits::max_pipeline_items`].
    pub async fn pipeline<I, T, F, Fut>(
        &self,
        items: I,
        concurrency: usize,
        mut run: F,
    ) -> Result<Vec<Result<T, AgentCallError>>, WorkflowError>
    where
        I: IntoIterator,
        I::IntoIter: Send,
        I::Item: Send,
        T: Send,
        F: FnMut(WorkflowContext, I::Item) -> Fut + Send,
        Fut: Future<Output = Result<T, AgentCallError>> + Send,
    {
        if concurrency == 0 {
            return Err(WorkflowError::InvalidConcurrency);
        }
        let items: Vec<I::Item> = match self.inner.limits.max_pipeline_items {
            Some(limit) => {
                let kept: Vec<I::Item> = items.into_iter().take(limit.saturating_add(1)).collect();
                if kept.len() > limit {
                    return Err(WorkflowError::TooManyItems {
                        limit,
                        count: kept.len(),
                    });
                }
                kept
            }
            None => items.into_iter().collect(),
        };

        let context = self.clone();
        let results = stream::iter(items)
            .map(move |item| {
                let context = context.clone();
                run(context, item)
            })
            .buffered(concurrency)
            .collect()
            .await;
        Ok(results)
    }

    async fn begin(&self, opts: AgentOpts) -> Result<Applied, AgentCallError> {
        let AgentOpts {
            label,
            model,
            system,
        } = opts;
        let started = self.start(label).await?;
        let provider = self.inner.providers.for_model(model.as_ref());
        let mut config =
            SubagentConfig::new(provider).with_stall_timeout(self.inner.limits.stall_timeout);
        config = match system {
            SystemOverride::Inherit => config,
            SystemOverride::Clear => config.without_system_prompt(),
            SystemOverride::Set(prompt) => config.with_system_prompt(prompt),
        };
        let agent = match self.inner.agents.build(config) {
            Ok(agent) => agent,
            Err(error) => {
                let error = AgentCallError::from(error);
                self.finish(
                    &started,
                    AgentStatus::Failed,
                    Usage::default(),
                    Some(format!("{error:?}")),
                );
                return Err(error);
            }
        };
        Ok(Applied { started, agent })
    }

    async fn run_turn<T, F, Fut>(
        &self,
        started: &Started,
        mut make_turn: F,
    ) -> Result<T, AgentCallError>
    where
        F: FnMut(Arc<AtomicBool>) -> Fut,
        Fut: Future<Output = Result<(T, Usage), AgentCallError>>,
    {
        let max_attempts = self.inner.limits.max_attempts.max(1);
        let mut attempt = 1;
        let mut failed_usage = Usage::default();
        loop {
            let saw_tool = Arc::new(AtomicBool::new(false));
            let outcome = tokio::select! {
                biased;
                result = self.with_timeout(make_turn(Arc::clone(&saw_tool))) => result,
                () = self.inner.cancellation.cancelled() => Err(AgentCallError::Cancelled),
            };
            let outcome = match outcome {
                Err(_) if self.is_cancelled() => Err(AgentCallError::Cancelled),
                other => other,
            };
            match outcome {
                Ok(value) => return self.settle(started, Ok(value), failed_usage),
                Err(error)
                    if attempt < max_attempts
                        && error.is_retryable()
                        && !saw_tool.load(Ordering::SeqCst) =>
                {
                    // Count what the failed attempt consumed before retrying,
                    // so the call's usage covers every attempt.
                    failed_usage += error.usage();
                    let delay = self.retry_delay(started.seq, attempt);
                    self.record_retry(started, attempt, delay, &error);
                    if self.sleep(delay).await.is_err() {
                        return self.settle(started, Err(AgentCallError::Cancelled), failed_usage);
                    }
                    // Counted only once the backoff completes, so a retry
                    // interrupted by cancellation is not reported as run.
                    self.stats_mut().retries += 1;
                    attempt += 1;
                }
                Err(error) => {
                    if attempt > 1 {
                        let mut usage = failed_usage;
                        usage += error.usage();
                        let error = AgentCallError::RetriesExhausted {
                            attempts: attempt,
                            usage,
                            source: Box::new(error),
                        };
                        return self.settle(started, Err(error), Usage::default());
                    }
                    return self.settle(started, Err(error), failed_usage);
                }
            }
        }
    }

    async fn with_timeout<T>(
        &self,
        turn: impl Future<Output = Result<T, AgentCallError>>,
    ) -> Result<T, AgentCallError> {
        let Some(duration) = self.inner.limits.agent_timeout else {
            return turn.await;
        };
        tokio::time::timeout(duration, turn)
            .await
            .map_err(|_| self.timeout_error())?
    }

    fn timeout_error(&self) -> AgentCallError {
        let after_ms = self.inner.limits.agent_timeout.map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
        AgentCallError::Timeout { after_ms }
    }

    async fn sleep(&self, delay: Duration) -> Result<(), AgentCallError> {
        tokio::select! {
            biased;
            () = self.inner.cancellation.cancelled() => Err(AgentCallError::Cancelled),
            () = tokio::time::sleep(delay) => Ok(()),
        }
    }

    fn retry_delay(&self, seq: u64, attempt: u32) -> Duration {
        const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
        let factor = 1_u32 << attempt.saturating_sub(1).min(16);
        let base = self
            .inner
            .limits
            .retry_base_delay
            .saturating_mul(factor)
            .min(MAX_RETRY_DELAY);
        if base.is_zero() {
            return base;
        }
        // Spread concurrent calls so a throttled fan-out does not retry in
        // lockstep. Derived from the run-wide sequence number, so it needs no
        // RNG and stays deterministic for tests.
        let jitter = 0.8 + f64::from((seq % 21) as u32) / 100.0;
        base.mul_f64(jitter)
    }

    fn record_retry(
        &self,
        started: &Started,
        attempt: u32,
        delay: Duration,
        error: &AgentCallError,
    ) {
        self.emit(WorkflowEvent::AgentRetried {
            seq: started.seq,
            label: started.label.clone(),
            phase: self.phase.to_vec(),
            attempt,
            delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            error: format!("{error:?}"),
        });
    }

    fn settle<T>(
        &self,
        started: &Started,
        outcome: Result<(T, Usage), AgentCallError>,
        failed_usage: Usage,
    ) -> Result<T, AgentCallError> {
        match outcome {
            Ok((value, usage)) => {
                let mut total = failed_usage;
                total += usage;
                self.finish(started, AgentStatus::Completed, total, None);
                Ok(value)
            }
            Err(error) => {
                let status = if matches!(&error, AgentCallError::Cancelled) {
                    AgentStatus::Cancelled
                } else {
                    AgentStatus::Failed
                };
                let mut total = failed_usage;
                total += error.usage();
                self.finish(started, status, total, Some(format!("{error:?}")));
                Err(error)
            }
        }
    }

    async fn start(&self, label: Option<String>) -> Result<Started, AgentCallError> {
        if self.is_cancelled() {
            self.stats_mut().agents_cancelled += 1;
            return Err(AgentCallError::Cancelled);
        }
        // Numbers are allocated before the budget checks and the concurrency
        // wait, so a rejected call also consumes one and can be reported.
        let seq = self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let label = label.unwrap_or_else(|| format!("agent-{seq}"));
        self.check_token_budget(seq, &label)?;
        if let Some(limit) = self.inner.limits.max_agents {
            let limit64 = u64::try_from(limit).unwrap_or(u64::MAX);
            if seq > limit64 {
                let error = WorkflowError::AgentBudgetExceeded {
                    limit,
                    requested: seq,
                };
                self.reject(seq, &label, &error);
                return Err(error.into());
            }
        }

        let permit = match self.acquire_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                self.stats_mut().agents_cancelled += 1;
                return Err(error);
            }
        };
        if self.is_cancelled() {
            self.stats_mut().agents_cancelled += 1;
            return Err(AgentCallError::Cancelled);
        }
        self.check_token_budget(seq, &label)?;
        let started = Instant::now();
        self.stats_mut().agents_started += 1;
        self.emit(WorkflowEvent::AgentStarted {
            seq,
            label: label.clone(),
            phase: self.phase.to_vec(),
        });

        Ok(Started {
            seq,
            label,
            began: started,
            _permit: permit,
        })
    }

    /// Counts a budget rejection and reports it as
    /// [`WorkflowEvent::AgentRejected`].
    fn reject(&self, seq: u64, label: &str, error: &WorkflowError) {
        self.stats_mut().agents_rejected += 1;
        self.emit(WorkflowEvent::AgentRejected {
            seq,
            label: label.to_owned(),
            phase: self.phase.to_vec(),
            error: format!("{error:?}"),
        });
    }

    fn check_token_budget(&self, seq: u64, label: &str) -> Result<(), AgentCallError> {
        let Some(limit) = self.inner.limits.max_total_tokens else {
            return Ok(());
        };
        let used = self.stats().total_tokens();
        if used >= limit {
            let error = WorkflowError::TokenBudgetExceeded { limit, used };
            self.reject(seq, label, &error);
            return Err(error.into());
        }
        Ok(())
    }

    async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit, AgentCallError> {
        let semaphore = Arc::clone(&self.inner.semaphore);
        tokio::select! {
            permit = semaphore.acquire_owned() => {
                permit.map_err(|_| AgentCallError::Cancelled)
            }
            () = self.inner.cancellation.cancelled() => Err(AgentCallError::Cancelled),
        }
    }

    fn finish(&self, started: &Started, status: AgentStatus, usage: Usage, error: Option<String>) {
        debug_assert_eq!(
            error.is_some(),
            status != AgentStatus::Completed,
            "failed and cancelled calls carry an error, completed calls do not"
        );
        let duration_ms = u64::try_from(started.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        {
            let mut counters = self.stats_mut();
            match status {
                AgentStatus::Completed => counters.agents_completed += 1,
                AgentStatus::Failed => counters.agents_failed += 1,
                AgentStatus::Cancelled => counters.agents_cancelled += 1,
            }
            counters.usage += usage;
        }
        self.emit(WorkflowEvent::AgentFinished {
            seq: started.seq,
            label: started.label.clone(),
            phase: self.phase.to_vec(),
            status,
            usage,
            duration_ms,
            error,
        });
    }

    fn stats_mut(&self) -> std::sync::MutexGuard<'_, RunStats> {
        self.inner
            .stats
            .lock()
            .expect("stats are updated only in non-panicking critical sections")
    }
}

fn record_tool_start(saw_tool: &AtomicBool, event: &AgentEvent) {
    if matches!(event, AgentEvent::ToolStarted { .. }) {
        saw_tool.store(true, Ordering::SeqCst);
    }
}

impl fmt::Debug for WorkflowContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkflowContext")
            .field("phase", &self.phase)
            .field("limits", &self.inner.limits)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use agnes_agent::{
        AgentConfig, ContentBlock, Prompt, RequestContext, Text, Tool, ToolAccess, ToolError,
        ToolId, ToolName,
    };
    use agnes_provider::{
        CompletionRequest, CompletionResponse, MockProvider, ModelId, Provider, ProviderError,
        ProviderKind, StopReason, Usage,
    };
    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::{AgentOpts, WorkflowContext};
    use crate::{AgentCallError, WorkflowLimits};

    #[tokio::test]
    async fn retries_exhausted_reports_usage_from_every_attempt() {
        use agnes_agent::TurnError;

        let spec = AgentConfig::builder().build().expect("the spec builds");
        let context = WorkflowContext::new(
            Arc::new(MockProvider::new()),
            spec,
            WorkflowLimits::default()
                .with_max_attempts(2)
                .with_retry_base_delay(Duration::from_millis(1)),
        );
        let started = context.start(None).await.expect("the call starts");
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);

        let error = context
            .run_turn(&started, move |_saw_tool| {
                let counter = Arc::clone(&counter);
                async move {
                    let attempt = counter.fetch_add(1, Ordering::SeqCst);
                    let outcome: Result<((), Usage), AgentCallError> =
                        Err(AgentCallError::Turn(TurnError::Stalled {
                            after_ms: 1,
                            usage: Usage {
                                input_tokens: u32::try_from(attempt + 1)
                                    .expect("the test attempt fits in u32"),
                                output_tokens: 1,
                            },
                        }));
                    outcome
                }
            })
            .await
            .expect_err("both attempts fail");

        let expected = Usage {
            input_tokens: 3,
            output_tokens: 2,
        };
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(matches!(
            &error,
            AgentCallError::RetriesExhausted {
                attempts: 2,
                usage,
                ..
            } if *usage == expected
        ));
        assert_eq!(error.usage(), expected);
        assert_eq!(context.stats().usage, expected);
        assert_eq!(context.stats().agents_failed, 1);
    }

    #[test]
    fn retry_classification_matches_kernel_errors() {
        use agnes_agent::{AgentError, BudgetLimit, TurnError};

        let status = |code| ProviderError::Status {
            status: code,
            body: Text::from(""),
            retry_after: None,
        };
        assert!(
            TurnError::Stalled {
                after_ms: 1,
                usage: Usage::default(),
            }
            .is_retryable()
        );
        assert!(
            TurnError::Provider {
                source: status(429),
                usage: Usage::default(),
            }
            .is_retryable()
        );
        // 501 is not retryable in the kernel's classification, even though it
        // is a 5xx, so the workflow must not widen the set.
        assert!(
            !TurnError::Provider {
                source: status(501),
                usage: Usage::default(),
            }
            .is_retryable()
        );
        assert!(
            !TurnError::Cancelled {
                usage: Usage::default(),
            }
            .is_retryable()
        );
        assert!(
            !TurnError::DeadlineExceeded {
                usage: Usage::default(),
            }
            .is_retryable()
        );
        assert!(
            !TurnError::BudgetExceeded {
                limit: BudgetLimit::Tokens,
                usage: Usage::default(),
            }
            .is_retryable()
        );

        assert!(
            AgentError::from(TurnError::Stalled {
                after_ms: 1,
                usage: Usage::default(),
            })
            .is_retryable()
        );
        assert!(
            !AgentError::from(TurnError::Cancelled {
                usage: Usage::default(),
            })
            .is_retryable()
        );
    }

    struct CancelTool;

    #[async_trait]
    impl Tool for CancelTool {
        fn name(&self) -> &'static str {
            "Cancel"
        }

        fn description(&self) -> &'static str {
            "cancels the enclosing request"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn access(&self) -> ToolAccess {
            ToolAccess::ReadOnly
        }

        async fn call(&self, context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            context.cancellation().cancel();
            Ok(Text::from("cancelled"))
        }
    }

    fn tool_use_response(id: &str, name: &str) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::ToolUse {
                id: ToolId::try_from(id).unwrap(),
                name: ToolName::try_from(name).unwrap(),
                input: json!({}),
            }],
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        }
    }

    fn text_response(value: &str) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    struct SlowProvider {
        model: ModelId,
    }

    #[async_trait]
    impl Provider for SlowProvider {
        async fn complete(
            &self,
            _request: CompletionRequest<'_>,
        ) -> Result<CompletionResponse, ProviderError> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            unreachable!("the attempt timeout expires before the answer arrives")
        }

        fn model(&self) -> &ModelId {
            &self.model
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    /// A structured answer type for the `agent_as` path.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct Answer {
        value: String,
    }

    #[tokio::test]
    async fn a_structured_attempt_timeout_is_reported_as_timeout() {
        // Read the field so the schema type has no dead code.
        let _ = Answer {
            value: String::new(),
        }
        .value;
        let spec = AgentConfig::builder().build().expect("the spec builds");
        let provider = Arc::new(SlowProvider {
            model: ModelId::try_from("slow").expect("the test model id is valid"),
        });
        let context = WorkflowContext::new(
            provider,
            spec,
            WorkflowLimits::default()
                .with_max_attempts(1)
                .with_agent_timeout(Duration::from_millis(5)),
        );

        let error = context
            .agent_as::<Answer>(
                Prompt::try_from("hi").expect("the prompt is valid"),
                AgentOpts::new(),
            )
            .await
            .expect_err("the attempt times out");
        assert!(
            matches!(error, AgentCallError::Timeout { .. }),
            "got {error}"
        );
    }

    #[tokio::test]
    async fn a_structured_engine_turn_timeout_is_nested_under_agent_error() {
        use agnes_agent::{AgentError, TurnError};

        let spec = AgentConfig::builder()
            .with_turn_timeout(Duration::from_millis(5))
            .build()
            .expect("the spec builds");
        let provider = Arc::new(SlowProvider {
            model: ModelId::try_from("slow").expect("the test model id is valid"),
        });
        let context = WorkflowContext::new(
            provider,
            spec,
            WorkflowLimits::default()
                .with_max_attempts(2)
                .with_agent_timeout(Duration::from_secs(10)),
        );

        let error = context
            .agent_as::<Answer>(
                Prompt::try_from("hi").expect("the prompt is valid"),
                AgentOpts::new(),
            )
            .await
            .expect_err("the engine turn timeout fires");
        assert!(
            matches!(
                error,
                AgentCallError::Agent(AgentError::Turn(TurnError::DeadlineExceeded { .. }))
            ),
            "got {error}"
        );
        assert_eq!(context.stats().retries, 0);
    }

    #[tokio::test]
    async fn a_cancelled_run_passes_cancellation_to_subagents() {
        // The tool cancels the context it was handed. Only a run whose
        // subagents share the run's cancellation signal observes that cancel.
        let spec = AgentConfig::builder()
            .with_tools([CancelTool])
            .build()
            .expect("the spec builds");
        let provider = MockProvider::with_responses([
            tool_use_response("c1", "Cancel"),
            text_response("done"),
        ]);
        let context = WorkflowContext::new(Arc::new(provider), spec, WorkflowLimits::default());

        let error = context
            .agent(
                Prompt::try_from("hi").expect("the prompt is valid"),
                AgentOpts::new(),
            )
            .await
            .expect_err("the turn is aborted");
        assert!(matches!(error, AgentCallError::Cancelled), "got {error}");
        assert!(
            context.is_cancelled(),
            "cancelling through the subagent context reaches the run"
        );
    }

    struct DeadlineProbe(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait]
    impl Tool for DeadlineProbe {
        fn name(&self) -> &'static str {
            "DeadlineProbe"
        }

        fn description(&self) -> &'static str {
            "records whether the request context carried a deadline"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn access(&self) -> ToolAccess {
            ToolAccess::ReadOnly
        }

        async fn call(&self, context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            self.0.store(context.deadline().is_some(), Ordering::SeqCst);
            Ok(Text::from("probed"))
        }
    }

    #[tokio::test]
    async fn agent_timeout_is_not_forwarded_as_a_request_deadline() {
        let saw_deadline = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spec = AgentConfig::builder()
            .with_tools([DeadlineProbe(Arc::clone(&saw_deadline))])
            .build()
            .expect("the spec builds");
        let provider = MockProvider::with_responses([
            tool_use_response("c1", "DeadlineProbe"),
            text_response("done"),
        ]);
        let context = WorkflowContext::new(
            Arc::new(provider),
            spec,
            WorkflowLimits::default().with_agent_timeout(Duration::from_secs(10)),
        );

        let value = context
            .agent(
                Prompt::try_from("hi").expect("the prompt is valid"),
                AgentOpts::new(),
            )
            .await
            .expect("the call completes");
        assert_eq!(value, "done");
        assert!(
            !saw_deadline.load(Ordering::SeqCst),
            "agent_timeout must stay owned by the outer wall-clock timer"
        );
    }

    #[tokio::test]
    async fn an_engine_turn_timeout_is_reported_as_a_turn_error_without_retry() {
        use agnes_agent::TurnError;

        let spec = AgentConfig::builder()
            .with_turn_timeout(Duration::from_millis(5))
            .build()
            .expect("the spec builds");
        let provider = Arc::new(SlowProvider {
            model: ModelId::try_from("slow").expect("the test model id is valid"),
        });
        let context = WorkflowContext::new(
            provider,
            spec,
            WorkflowLimits::default()
                .with_max_attempts(2)
                .with_agent_timeout(Duration::from_secs(10)),
        );

        let error = context
            .agent(
                Prompt::try_from("hi").expect("the prompt is valid"),
                AgentOpts::new(),
            )
            .await
            .expect_err("the engine turn timeout fires");
        assert!(
            matches!(
                error,
                AgentCallError::Turn(TurnError::DeadlineExceeded { .. })
            ),
            "got {error}"
        );
        assert_eq!(context.stats().retries, 0);
    }
}
