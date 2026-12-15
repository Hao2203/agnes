use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agnes_agent::{
    Agent, AgentConfig, AgentError, AgentEvent, AgentFactory, Cancellation, KernelAgentFactory,
    Prompt, RequestContext, StructuredOutputError, SubagentConfig, SystemOverride, TurnCall,
    TurnError, TurnResult, TurnSession, TurnStreamEvent, repair_prompt, schema_for,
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

/// Builds the request context for one subagent attempt.
///
/// Every attempt runs under the run's cancellation signal, so cancelling the
/// workflow also cancels the turns it spawned, and under a fresh deadline when
/// [`WorkflowLimits::agent_timeout`] is set.
#[derive(Clone)]
struct CallContext {
    cancellation: Cancellation,
    timeout: Option<Duration>,
}

impl CallContext {
    fn context(&self) -> RequestContext {
        let context = RequestContext::new().with_cancellation(self.cancellation.clone());
        match self.timeout {
            Some(timeout) => context.with_deadline(Instant::now() + timeout),
            None => context,
        }
    }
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
    /// Retryable failures are retried up to [`WorkflowLimits::max_attempts`];
    /// when every attempt fails the returned error is
    /// [`AgentCallError::RetriesExhausted`] wrapping the last failure. A retry
    /// reruns the whole turn from a fresh history, so tools may run more than
    /// once.
    pub async fn agent(&self, prompt: Prompt, opts: AgentOpts) -> Result<String, AgentCallError> {
        let Applied { started, agent } = self.begin(opts).await?;
        let call = self.call_context();
        let turn = move |saw_tool: Arc<AtomicBool>| {
            let agent = agent.clone();
            let prompt = prompt.clone();
            let context = call.context();
            async move {
                let mut session = TurnSession::in_memory();
                let result =
                    run_stream_capture(&agent, &mut session, &context, prompt, None, saw_tool)
                        .await
                        .map_err(AgentCallError::from)?;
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
    /// Returns the same errors as [`WorkflowContext::agent`], plus
    /// [`AgentCallError::Agent`] when the model cannot produce a value matching
    /// `T`.
    pub async fn agent_as<T>(&self, prompt: Prompt, opts: AgentOpts) -> Result<T, AgentCallError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let Applied { started, agent } = self.begin(opts).await?;
        let call = self.call_context();
        let turn = move |saw_tool: Arc<AtomicBool>| {
            let agent = agent.clone();
            let prompt = prompt.clone();
            let context = call.context();
            async move {
                let schema = schema_for::<T>()?;
                let mut session = TurnSession::in_memory();
                let first = run_stream_capture(
                    &agent,
                    &mut session,
                    &context,
                    prompt,
                    Some(&schema),
                    Arc::clone(&saw_tool),
                )
                .await
                .map_err(AgentCallError::from)?;
                let first_usage = first.usage;
                match first.parse::<T>() {
                    Ok(value) => Ok((value, first_usage)),
                    Err(StructuredOutputError::InvalidJson { message }) => {
                        let repair =
                            repair_prompt(message.as_str()).map_err(AgentCallError::from)?;
                        let mut second = run_stream_capture(
                            &agent,
                            &mut session,
                            &context,
                            repair,
                            Some(&schema),
                            saw_tool,
                        )
                        .await
                        .map_err(|error| {
                            AgentCallError::from(error.with_added_usage(first_usage))
                        })?;
                        second.usage += first_usage;
                        let value = second
                            .parse::<T>()
                            .map_err(|error| AgentCallError::from(AgentError::from(error)))?;
                        Ok((value, second.usage))
                    }
                    Err(error) => Err(AgentCallError::from(AgentError::from(error))),
                }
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

    fn call_context(&self) -> CallContext {
        CallContext {
            cancellation: self.inner.cancellation.clone(),
            timeout: self.inner.limits.agent_timeout,
        }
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
                    Some(error.to_string()),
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
            // The turn shares this attempt's deadline, so it may report the
            // expiry itself before the outer timer fires. Both describe one
            // exceeded attempt, and the caller sees the run-level timeout.
            let outcome = match outcome {
                Err(_) if self.is_cancelled() => Err(AgentCallError::Cancelled),
                Err(error)
                    if self.inner.limits.agent_timeout.is_some() && is_turn_deadline(&error) =>
                {
                    Err(self.timeout_error())
                }
                other => other,
            };
            match outcome {
                Ok(value) => return self.settle(started, Ok(value), failed_usage),
                Err(error)
                    if attempt < max_attempts
                        && is_retryable(&error)
                        && !saw_tool.load(Ordering::SeqCst) =>
                {
                    // Count what the failed attempt consumed before retrying,
                    // so the call's usage covers every attempt.
                    failed_usage += error_usage(&error);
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
                    let error = if attempt > 1 {
                        AgentCallError::RetriesExhausted {
                            attempts: attempt,
                            source: Box::new(error),
                        }
                    } else {
                        error
                    };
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
            error: error.to_string(),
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
                total += error_usage(&error);
                self.finish(started, status, total, Some(error.to_string()));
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
            error: error.to_string(),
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

async fn run_stream_capture<'a>(
    agent: &'a Agent,
    session: &'a mut TurnSession,
    context: &'a RequestContext,
    prompt: Prompt,
    schema: Option<&'a serde_json::Value>,
    saw_tool: Arc<AtomicBool>,
) -> Result<TurnResult, TurnError> {
    let mut stream = agent
        .run_turn(TurnCall {
            session,
            context,
            prompt,
            output_schema: schema,
        })
        .await?;
    while let Some(item) = stream.next().await {
        match item? {
            TurnStreamEvent::Event(event) => {
                if matches!(event, AgentEvent::ToolStarted { .. }) {
                    saw_tool.store(true, Ordering::SeqCst);
                }
            }
            TurnStreamEvent::Finished(result) => return Ok(result),
        }
    }
    Err(TurnError::Incomplete {
        usage: Usage::default(),
    })
}

fn error_usage(error: &AgentCallError) -> Usage {
    match error {
        AgentCallError::Turn(error) | AgentCallError::Agent(AgentError::Turn(error)) => {
            error.usage()
        }
        AgentCallError::RetriesExhausted { source, .. } => error_usage(source),
        _ => Usage::default(),
    }
}

/// Whether `error` is a turn that observed this attempt's deadline.
///
/// Structured calls wrap the turn error in [`AgentError`], so both shapes
/// name the same underlying expiry.
fn is_turn_deadline(error: &AgentCallError) -> bool {
    matches!(
        error,
        AgentCallError::Turn(TurnError::DeadlineExceeded { .. })
            | AgentCallError::Agent(AgentError::Turn(TurnError::DeadlineExceeded { .. }))
    )
}

fn is_retryable(error: &AgentCallError) -> bool {
    match error {
        AgentCallError::Timeout { .. } => true,
        AgentCallError::Turn(error) | AgentCallError::Agent(AgentError::Turn(error)) => {
            is_retryable_turn(error)
        }
        _ => false,
    }
}

fn is_retryable_turn(error: &TurnError) -> bool {
    match error {
        TurnError::Stalled { .. } => true,
        TurnError::Provider { source, .. } => source.is_retryable(),
        _ => false,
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

    use super::{AgentOpts, WorkflowContext, is_retryable_turn};
    use crate::{AgentCallError, WorkflowLimits};

    #[test]
    fn retry_classification_matches_kernel_errors() {
        use agnes_agent::{BudgetLimit, TurnError};

        let status = |code| ProviderError::Status {
            status: code,
            body: Text::from(""),
            retry_after: None,
        };
        assert!(is_retryable_turn(&TurnError::Stalled {
            after_ms: 1,
            usage: Usage::default(),
        }));
        assert!(is_retryable_turn(&TurnError::Provider {
            source: status(429),
            usage: Usage::default(),
        }));
        // 501 is not retryable in the kernel's classification, even though it
        // is a 5xx, so the workflow must not widen the set.
        assert!(!is_retryable_turn(&TurnError::Provider {
            source: status(501),
            usage: Usage::default(),
        }));
        assert!(!is_retryable_turn(&TurnError::Cancelled {
            usage: Usage::default(),
        }));
        assert!(!is_retryable_turn(&TurnError::DeadlineExceeded {
            usage: Usage::default(),
        }));
        assert!(!is_retryable_turn(&TurnError::BudgetExceeded {
            limit: BudgetLimit::Tokens,
            usage: Usage::default(),
        }));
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
            unreachable!("the attempt deadline expires before the answer arrives")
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
}
