//! Provider backends for the Agnes agent.
//!
//! The crate exposes the object-safe [`Provider`] trait, a deterministic
//! [`MockProvider`] for offline use and tests, a [`ProviderBackend`] enum for
//! runtime backend selection, and — with the `anthropic` and `openai`
//! features — clients for the Anthropic Messages API and OpenAI-compatible
//! Chat Completions APIs. Backends are constructed explicitly; reading
//! configuration from the environment is left to the caller.

#[cfg(feature = "anthropic")]
mod anthropic;
mod api_key;
mod backend;
mod error;
#[cfg(any(feature = "anthropic", feature = "openai"))]
mod http;
mod mock;
mod model_id;
#[cfg(feature = "openai")]
mod openai;
mod provider;
#[cfg(any(feature = "anthropic", feature = "openai"))]
mod sse;

#[cfg(any(feature = "anthropic", feature = "openai"))]
pub use http::default_client;
#[cfg(feature = "anthropic")]
pub use anthropic::AnthropicProvider;
pub use api_key::{ApiKey, ApiKeyError};
pub use backend::ProviderBackend;
pub use error::ProviderError;
pub use mock::MockProvider;
pub use model_id::{ModelId, ModelIdError};
#[cfg(feature = "openai")]
pub use openai::OpenAiProvider;
pub use provider::{
    CompletionRequest, CompletionResponse, CompletionStream, Provider, ProviderCapabilities,
    ProviderFactory, ProviderKind, StopReason, StreamEvent, SystemBlock, Usage,
};
