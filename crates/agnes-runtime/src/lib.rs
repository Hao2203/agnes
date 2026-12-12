//! Request-scoped runtime context shared by the kernel and its hosts.
//!
//! The kernel does not model tenants, identities, or sessions. A host puts
//! whatever request-scoped resources it needs into [`RequestContext`] and
//! passes the same value through tools, approval policies, observers, and
//! context policies. Nothing here is serialized or written to the event log:
//! extensions commonly hold credentials and connection pools.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agnes_message::Text;
use tokio::sync::watch;

/// A cloneable cancellation signal for one request or turn.
///
/// Clones share the same signal. Calling [`Cancellation::cancel`] on any clone
/// wakes every [`Cancellation::cancelled`] waiter.
#[derive(Clone)]
pub struct Cancellation {
    sender: watch::Sender<bool>,
}

impl Cancellation {
    /// Creates a signal that is not yet cancelled.
    #[must_use]
    pub fn new() -> Self {
        let (sender, _receiver) = watch::channel(false);
        Self { sender }
    }

    /// Cancels the request. Idempotent.
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    /// Returns `true` once the signal has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    /// Completes once the signal is cancelled.
    ///
    /// Returns immediately when the signal is already cancelled. If every
    /// handle is dropped without cancelling, this returns as well: cancellation
    /// can no longer be signalled.
    pub async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow_and_update() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
    }
}

impl Default for Cancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Cancellation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Cancellation")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// Type-keyed request-scoped values.
///
/// Values are stored behind `Arc`, so retrieving one clones a handle rather
/// than the value. Each type has at most one value; inserting again replaces
/// the previous one.
#[derive(Clone, Default)]
pub struct Extensions {
    entries: Arc<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Extensions {
    /// Inserts `value`, replacing any value of the same type.
    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        Arc::make_mut(&mut self.entries).insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// Returns the value of type `T`, if one was inserted.
    #[must_use]
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.entries
            .get(&TypeId::of::<T>())
            .and_then(|value| Arc::clone(value).downcast::<T>().ok())
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Values may hold credentials, so only the count is printable.
        formatter
            .debug_struct("Extensions")
            .field("len", &self.entries.len())
            .finish()
    }
}

/// Request-scoped tracing, deadline, cancellation, and host extensions.
///
/// The default context has no trace id, no deadline, is not cancelled, and
/// carries no extensions.
#[derive(Clone, Default)]
pub struct RequestContext {
    trace_id: Option<Text>,
    deadline: Option<Instant>,
    cancellation: Cancellation,
    extensions: Extensions,
}

impl RequestContext {
    /// Creates an empty request context.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the trace identifier passed to tools, policies, and observers.
    #[must_use]
    pub fn with_trace_id(mut self, trace_id: impl Into<Text>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }

    /// Sets the absolute deadline for the request.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Uses `cancellation` as this request's cancellation signal.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Adds a host-defined request-scoped value.
    #[must_use]
    pub fn with_extension<T: Any + Send + Sync>(mut self, value: T) -> Self {
        self.extensions.insert(value);
        self
    }

    /// The trace identifier, when one was set.
    #[must_use]
    pub fn trace_id(&self) -> Option<&Text> {
        self.trace_id.as_ref()
    }

    /// The absolute deadline, when one was set.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Time left before the deadline; zero once it has passed.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// The request's cancellation signal.
    #[must_use]
    pub fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Returns a host-defined value of type `T`, if one was set.
    #[must_use]
    pub fn extension<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.extensions.get::<T>()
    }
}

impl fmt::Debug for RequestContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestContext")
            .field("trace_id", &self.trace_id)
            .field("deadline", &self.deadline)
            .field("cancelled", &self.cancellation.is_cancelled())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Cancellation, RequestContext};

    #[tokio::test]
    async fn cancellation_is_shared_across_clones() {
        let cancellation = Cancellation::new();
        let clone = cancellation.clone();
        assert!(!clone.is_cancelled());
        cancellation.cancel();
        assert!(clone.is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), clone.cancelled())
            .await
            .expect("cancelled() completes after cancel");
    }

    #[test]
    fn deadline_remaining_never_underflows() {
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("the test clock is after the epoch");
        let context = RequestContext::new().with_deadline(past);
        assert_eq!(context.remaining(), Some(Duration::ZERO));
    }

    #[test]
    fn extensions_return_the_stored_arc() {
        let context = RequestContext::new().with_extension(String::from("tenant-a"));
        let value = context.extension::<String>().expect("extension is present");
        assert_eq!(value.as_str(), "tenant-a");
    }
}
