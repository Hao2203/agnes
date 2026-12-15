//! The low-level seam layers wrap.
//!
//! A layer implements [`Layer`] for the service it wraps and returns a
//! [`TurnService`]. The builder composes layers statically and erases the
//! resulting chain once in [`crate::AgentBuilder::build`].
//!
//! Layer contract:
//! - forward events as they arrive; do not buffer the whole turn;
//! - retry a turn only before any `ToolStarted` event has been forwarded;
//! - enforce a timeout around the returned stream, not around the future that
//!   builds it.

pub use agnes_turn::{
    Layer, TurnCall, TurnService, TurnStream, TurnStreamEvent, drain_turn, drive_turn,
};
