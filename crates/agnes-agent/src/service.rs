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
        Self {
            provider,
            tools: config.tools,
            system_prompt: config.system_prompt,
            engine: TurnEngine::new(config.turn),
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
