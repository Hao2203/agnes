//! The default [`TurnService`] and its object-safe adapter.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agnes_message::Prompt;
use agnes_provider::Provider;
use agnes_tool::ToolRegistry;
use agnes_turn::{TurnCall, TurnEngine, TurnError, TurnService, TurnStream};

use crate::config::AgentConfig;
use crate::schema;

/// The default turn service: a configured [`TurnEngine`] plus its provider and
/// tools.
///
/// Built by [`crate::Agent::builder`]. Implement [`crate::raw::Layer`] to wrap
/// it.
pub struct KernelService {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    system_prompt: Option<Prompt>,
    engine: TurnEngine,
}

impl fmt::Debug for KernelService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KernelService")
            .field("tools", &self.tools)
            .field("system_prompt", &self.system_prompt)
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

impl KernelService {
    pub(crate) fn new(provider: Arc<dyn Provider>, config: AgentConfig) -> Self {
        let mut engine = TurnEngine::new(config.max_output);
        if let Some(max_iterations) = config.max_iterations {
            engine = engine.with_max_iterations(max_iterations);
        }
        if let Some(timeout) = config.stall_timeout {
            engine = engine.with_stall_timeout(timeout);
        }
        if let Some(timeout) = config.turn_timeout {
            engine = engine.with_turn_timeout(timeout);
        }
        if let Some(timeout) = config.tool_timeout {
            engine = engine.with_tool_timeout(timeout);
        }
        engine = engine
            .with_max_tool_result_bytes(config.max_tool_result_bytes)
            .with_turn_budget(config.turn_budget)
            .with_history_policy(config.history_policy)
            .with_context_budget(config.context_budget)
            .with_context_window(config.context_window);
        if let Some(summarizer) = config.summarizer {
            engine = engine.with_summarizer(summarizer);
        }
        Self {
            provider,
            tools: config.tools,
            system_prompt: config.system_prompt,
            engine,
        }
    }
}

impl TurnService for KernelService {
    fn run_turn<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a {
        let schema = call.output_schema.cloned().map(|mut schema| {
            schema::sanitize(&mut schema);
            schema
        });
        let provider = Arc::clone(&self.provider);
        let tools = self.tools.clone();
        let system = self.system_prompt.clone();
        let engine = self.engine.clone();
        async move {
            Ok(engine.run_stream(
                provider,
                tools,
                call.session,
                call.context,
                system,
                call.prompt,
                schema,
            ))
        }
    }
}

/// Object-safe adapter used by [`crate::Agent`].
pub(crate) trait DynTurnService: Send + Sync {
    fn run_turn<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a>>;
}

impl<S> DynTurnService for S
where
    S: TurnService + 'static,
{
    fn run_turn<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a>> {
        Box::pin(TurnService::run_turn(self, call))
    }
}
