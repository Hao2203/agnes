//! Provider backends for the Agnes agent.
//!
//! The crate exposes the object-safe [`Provider`] trait, a deterministic
//! [`MockProvider`] for offline use and tests, a [`ProviderBackend`] enum for
//! runtime backend selection, and — with the `anthropic` feature — a client
//! for the Anthropic Messages API. Backends are constructed explicitly;
//! reading configuration from the environment is left to the caller.

#[cfg(feature = "anthropic")]
mod anthropic;
mod api_key;
mod backend;
mod error;
mod mock;
mod model_id;
mod provider;

#[cfg(feature = "anthropic")]
pub use anthropic::AnthropicProvider;
pub use api_key::{ApiKey, ApiKeyError};
pub use backend::ProviderBackend;
pub use error::ProviderError;
pub use mock::MockProvider;
pub use model_id::{ModelId, ModelIdError};
pub use provider::{
    CompletionRequest, CompletionResponse, CompletionStream, Provider, ProviderFactory,
    ProviderKind, StopReason, StreamEvent, Usage,
};
