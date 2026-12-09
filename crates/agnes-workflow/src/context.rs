use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use agnes_agent::{AgentSpec, Prompt};
use agnes_provider::{ModelId, Provider, ProviderFactory, Usage};
use futures_util::stream::{self, StreamExt};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};

use crate::{AgentCallError, AgentStatus, WorkflowError, WorkflowEvent, WorkflowLimits};

/// Per-call options for [`WorkflowContext::agent`] and
/// [`WorkflowContext::agent_as`].
#[derive(Debug, Clone, Default)]
pub struct AgentOpts {
    label: Option<String>,
    model: Option<ModelId>,
    system: SystemOverride,
}

#[derive(Debug, Clone, Default)]
enum SystemOverride {
    #[default]
    Inherit,
    Set(Option<Prompt>),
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

    /// Replaces the spec's system prompt for this call only.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: Prompt) -> Self {
        self.system = SystemOverride::Set(Some(prompt));
        self
    }

    /// Removes the spec's system prompt for this call only.
    #[must_use]
    pub fn without_system_prompt(mut self) -> Self {
        self.system = SystemOverride::Set(None);
        self
    }
}

/// Aggregated counters for one workflow run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStats {
    /// Agent calls that acquired a concurrency slot.
    pub agents_started: u64,
    /// Calls that returned a final answer.
    pub agents_completed: u64,
    /// Calls that started and then failed.
    pub agents_failed: u64,
    /// Calls rejected because the run was cancelled.
    pub agents_cancelled: u64,
    /// Calls rejected because the agent budget was exhausted.
    pub agents_rejected: u64,
    /// Usage reported by successful provider round trips.
    ///
    /// Calls that failed mid-turn report no usage, so this is a lower bound on
    /// the tokens the backend actually processed.
    pub usage: Usage,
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
    spec: AgentSpec,
    limits: WorkflowLimits,
    semaphore: Arc<Semaphore>,
    cancelled: watch::Sender<bool>,
    events: broadcast::Sender<WorkflowEvent>,
    seq: AtomicU64,
    stats: Mutex<RunStats>,
}

struct Started {
    seq: u64,
    label: String,
    began: Instant,
    _permit: OwnedSemaphorePermit,
}

struct FixedFactory {
    provider: Arc<dyn Provider>,
}

impl ProviderFactory for FixedFactory {
    fn for_model(&self, _model: Option<&ModelId>) -> Arc<dyn Provider> {
        Arc::clone(&self.provider)
    }
}

impl WorkflowContext {
    /// Creates a run that shares one provider and one agent spec.
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, spec: AgentSpec, limits: WorkflowLimits) -> Self {
        Self::with_factory(Arc::new(FixedFactory { provider }), spec, limits)
    }

    /// Creates a run whose provider is chosen per call.
    ///
    /// [`AgentOpts::with_model`] passes the requested model to `factory`.
    #[must_use]
    pub fn with_factory(
        factory: Arc<dyn ProviderFactory>,
        spec: AgentSpec,
        limits: WorkflowLimits,
    ) -> Self {
        let (events, _receiver) = broadcast::channel(256);
        let (cancelled, _receiver) = watch::channel(false);
        let permits = limits
            .max_concurrent_agents
            .clamp(1, Semaphore::MAX_PERMITS);
        Self {
            inner: Arc::new(Inner {
                providers: factory,
                spec,
                limits,
                semaphore: Arc::new(Semaphore::new(permits)),
                cancelled,
                events,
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

    /// Marks the run as cancelled.
    ///
    /// Calls waiting for a concurrency slot fail with
    /// [`AgentCallError::Cancelled`], and later calls are rejected. Calls that
    /// are already talking to the provider run to completion.
    pub fn cancel(&self) {
        self.inner.cancelled.send_replace(true);
    }

    /// Returns `true` once [`WorkflowContext::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.inner.cancelled.borrow()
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
        let _ = self.inner.events.send(WorkflowEvent::Log {
            phase: self.phase.to_vec(),
            message: message.into(),
        });
    }

    /// Runs one agent against a fresh history and returns its final text.
    ///
    /// # Errors
    ///
    /// Returns [`AgentCallError::Cancelled`] when the run is cancelled before
    /// the call starts, [`AgentCallError::Workflow`] when a run-wide limit
    /// rejects the call, and [`AgentCallError::Turn`] when the provider or the
    /// tool loop fails.
    pub async fn agent(&self, prompt: Prompt, opts: AgentOpts) -> Result<String, AgentCallError> {
        let AgentOpts {
            label,
            model,
            system,
        } = opts;
        let started = self.start(label).await?;
        let spec = match self.apply_system(system) {
            Ok(spec) => spec,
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
        let provider = self.inner.providers.for_model(model.as_ref());

        match spec.run_once(provider.as_ref(), prompt).await {
            Ok(run) => {
                self.finish(&started, AgentStatus::Completed, run.result.usage, None);
                Ok(run.result.final_text.as_str().to_owned())
            }
            Err(error) => {
                let error = AgentCallError::from(error);
                self.finish(
                    &started,
                    AgentStatus::Failed,
                    Usage::default(),
                    Some(error.to_string()),
                );
                Err(error)
            }
        }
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
        let AgentOpts {
            label,
            model,
            system,
        } = opts;
        let started = self.start(label).await?;
        let spec = match self.apply_system(system) {
            Ok(spec) => spec,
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
        let provider = self.inner.providers.for_model(model.as_ref());

        match spec.run_once_as::<T, _>(provider.as_ref(), prompt).await {
            Ok(run) => {
                self.finish(&started, AgentStatus::Completed, run.result.usage, None);
                Ok(run.value)
            }
            Err(error) => {
                let error = AgentCallError::from(error);
                self.finish(
                    &started,
                    AgentStatus::Failed,
                    Usage::default(),
                    Some(error.to_string()),
                );
                Err(error)
            }
        }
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
        run: F,
    ) -> Result<Vec<Result<T, AgentCallError>>, WorkflowError>
    where
        I: IntoIterator,
        I::IntoIter: Send,
        I::Item: Send,
        T: Send,
        F: Fn(WorkflowContext, I::Item) -> Fut + Send,
        Fut: Future<Output = Result<T, AgentCallError>> + Send,
    {
        if concurrency == 0 {
            return Err(WorkflowError::InvalidConcurrency);
        }
        let items: Vec<I::Item> = items.into_iter().collect();
        if let Some(limit) = self.inner.limits.max_pipeline_items {
            if items.len() > limit {
                return Err(WorkflowError::TooManyItems {
                    limit,
                    count: items.len(),
                });
            }
        }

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

    fn apply_system(&self, system: SystemOverride) -> Result<AgentSpec, agnes_agent::BuildError> {
        match system {
            SystemOverride::Inherit => Ok(self.inner.spec.clone()),
            SystemOverride::Set(prompt) => self.inner.spec.with_system_prompt(prompt.as_ref()),
        }
    }

    async fn start(&self, label: Option<String>) -> Result<Started, AgentCallError> {
        if self.is_cancelled() {
            self.stats_mut().agents_cancelled += 1;
            return Err(AgentCallError::Cancelled);
        }
        let seq = self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(limit) = self.inner.limits.max_agents {
            let limit64 = u64::try_from(limit).unwrap_or(u64::MAX);
            if seq > limit64 {
                self.stats_mut().agents_rejected += 1;
                return Err(WorkflowError::AgentBudgetExceeded {
                    limit,
                    requested: seq,
                }
                .into());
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
        let started = Instant::now();
        let label = label.unwrap_or_else(|| format!("agent-{seq}"));
        self.stats_mut().agents_started += 1;
        let _ = self.inner.events.send(WorkflowEvent::AgentStarted {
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

    async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit, AgentCallError> {
        let semaphore = Arc::clone(&self.inner.semaphore);
        tokio::select! {
            permit = semaphore.acquire_owned() => {
                permit.map_err(|_| AgentCallError::Cancelled)
            }
            () = self.cancelled() => Err(AgentCallError::Cancelled),
        }
    }

    async fn cancelled(&self) {
        let mut receiver = self.inner.cancelled.subscribe();
        if *receiver.borrow_and_update() {
            return;
        }
        let _ = receiver.changed().await;
    }

    fn finish(&self, started: &Started, status: AgentStatus, usage: Usage, error: Option<String>) {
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
        let _ = self.inner.events.send(WorkflowEvent::AgentFinished {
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
            .unwrap_or_else(PoisonError::into_inner)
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
