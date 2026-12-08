//! Provider backends for the Agnes agent.
//!
//! The crate exposes the object-safe [`Provider`] trait, a deterministic
//! [`MockProvider`] for offline use and tests, and — with the `anthropic`
//! feature — a client for the Anthropic Messages API. [`ProviderConfig`]
//! selects a backend from the environment.

#[cfg(feature = "anthropic")]
mod anthropic;
mod api_key;
mod config;
mod error;
mod mock;
mod model_id;
mod provider;

pub use api_key::{ApiKey, ApiKeyError};
pub use config::{ProviderConfig, ProviderConfigError};
pub use error::ProviderError;
pub use mock::MockProvider;
pub use model_id::{ModelId, ModelIdError};
pub use provider::{
    CompletionRequest, CompletionResponse, Provider, ProviderKind, StopReason, Usage,
};
