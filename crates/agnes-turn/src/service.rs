//! The turn-level service seam: what one turn invocation needs, the trait a
//! service implements, and the trait that wraps a service.

use std::future::Future;
use std::pin::Pin;

use agnes_message::Prompt;
use agnes_runtime::RequestContext;

use crate::TurnError;
use crate::session::TurnSession;
use crate::stream::TurnStream;

/// Everything one turn invocation needs from the host.
#[derive(Debug)]
pub struct TurnCall<'a> {
    /// The host-owned session the turn appends facts to.
    pub session: &'a mut TurnSession,
    /// Per-request tracing, deadline, cancellation, and host extensions.
    pub context: &'a RequestContext,
    /// The user prompt that starts the turn.
    pub prompt: Prompt,
    /// Optional JSON Schema constraining the final answer.
    pub output_schema: Option<&'a serde_json::Value>,
}

/// The turn-level seam layers wrap.
pub trait TurnService: Send + Sync {
    /// Runs one turn and returns its event stream.
    ///
    /// The stream borrows the session and context from `call`; it does not
    /// borrow `self`, so a service can be shared while sessions are exclusive.
    fn run_turn<'a>(
        &'a self,
        call: TurnCall<'a>,
    ) -> impl Future<Output = Result<TurnStream<'a>, TurnError>> + Send + 'a;
}

/// Wraps a turn service with additional behavior.
pub trait Layer<S> {
    /// The wrapped service this layer produces.
    type Service: TurnService;

    /// Wraps `inner`.
    fn layer(&self, inner: S) -> Self::Service;
}

/// Object-safe form of [`TurnService`], used by type-erasing facades such as
/// `Agent`.
pub trait DynTurnService: Send + Sync {
    /// Runs one turn and returns its event stream.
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
