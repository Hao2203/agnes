//! Provider selection from the process environment.

use std::fmt;

use agnes_message::Text;
use agnes_provider::{
    AnthropicProvider, ApiKey, ApiKeyError, MockProvider, ModelId, ModelIdError, ProviderBackend,
    ProviderError,
};
use thiserror::Error;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Selects and configures a provider backend from the environment.
pub(crate) struct ProviderConfig {
    inner: Inner,
}

enum Inner {
    Mock,
    Anthropic {
        base_url: Text,
        model: ModelId,
        auth: Auth,
        headers: Vec<(Text, Text)>,
    },
}

/// How an Anthropic request authenticates.
enum Auth {
    /// `x-api-key` header.
    ApiKey(ApiKey),
    /// `Authorization: Bearer` header, used by OAuth tokens.
    Bearer(ApiKey),
}

/// Why the Anthropic backend is being considered.
#[derive(Clone, Copy)]
enum AnthropicRequest {
    /// Credentials were found but no backend was named explicitly.
    Implicit,
    /// The user set `AGNES_PROVIDER=anthropic`.
    Explicit,
}

impl ProviderConfig {
    /// Reads configuration from the process environment.
    ///
    /// Recognised variables:
    ///
    /// - `AGNES_PROVIDER`: `mock` or `anthropic` (optional)
    /// - `ANTHROPIC_API_KEY`: sent as `x-api-key` (optional)
    /// - `ANTHROPIC_AUTH_TOKEN`: sent as a bearer token (optional)
    /// - `ANTHROPIC_BASE_URL`: defaults to `https://api.anthropic.com`
    /// - `AGNES_MODEL` / `ANTHROPIC_MODEL`: defaults to `claude-opus-5-5`
    /// - `ANTHROPIC_CUSTOM_HEADERS`: newline-separated `Name: value` lines
    ///
    /// When no credential is present the mock provider is selected unless
    /// `AGNES_PROVIDER=anthropic` was set explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError`] for an unknown `AGNES_PROVIDER` value,
    /// explicitly requested Anthropic without credentials, or an invalid
    /// model id, key, or header line.
    pub(crate) fn from_env() -> Result<Self, ProviderConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ProviderConfigError> {
        let requested = lookup("AGNES_PROVIDER").as_deref().and_then(non_empty);
        if let Some(value) = requested.as_deref() {
            match value {
                "mock" => return Ok(Self::mock()),
                "anthropic" => {}
                other => {
                    return Err(ProviderConfigError::UnknownProvider {
                        value: Text::from(other),
                    });
                }
            }
        }
        let request = if requested.is_some() {
            AnthropicRequest::Explicit
        } else {
            AnthropicRequest::Implicit
        };
        Self::from_anthropic(&lookup, request)
    }

    fn mock() -> Self {
        Self { inner: Inner::Mock }
    }

    fn from_anthropic(
        lookup: &impl Fn(&str) -> Option<String>,
        request: AnthropicRequest,
    ) -> Result<Self, ProviderConfigError> {
        let auth = match (
            lookup("ANTHROPIC_API_KEY").as_deref().and_then(non_empty),
            lookup("ANTHROPIC_AUTH_TOKEN")
                .as_deref()
                .and_then(non_empty),
        ) {
            (Some(key), _) => Some(Auth::ApiKey(
                ApiKey::try_from(key).map_err(ProviderConfigError::InvalidKey)?,
            )),
            (None, Some(token)) => Some(Auth::Bearer(
                ApiKey::try_from(token).map_err(ProviderConfigError::InvalidKey)?,
            )),
            (None, None) => None,
        };
        let Some(auth) = auth else {
            return match request {
                AnthropicRequest::Explicit => Err(ProviderConfigError::MissingCredentials),
                AnthropicRequest::Implicit => Ok(Self::mock()),
            };
        };
        let base_url = lookup("ANTHROPIC_BASE_URL")
            .as_deref()
            .and_then(non_empty)
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let model_value = lookup("AGNES_MODEL")
            .as_deref()
            .and_then(non_empty)
            .or_else(|| lookup("ANTHROPIC_MODEL").as_deref().and_then(non_empty))
            .unwrap_or_else(|| ModelId::DEFAULT.to_owned());
        let model = ModelId::try_from(model_value.as_str()).map_err(|source| {
            ProviderConfigError::InvalidModel {
                value: Text::from(model_value),
                source,
            }
        })?;
        let headers = lookup("ANTHROPIC_CUSTOM_HEADERS")
            .map(|raw| parse_headers(&raw))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            inner: Inner::Anthropic {
                base_url: Text::from(base_url),
                model,
                auth,
                headers,
            },
        })
    }

    /// Builds the selected provider.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when the Anthropic backend cannot be built,
    /// for example because its base URL or an extra header is invalid.
    pub(crate) fn build(self) -> Result<ProviderBackend, ProviderError> {
        match self.inner {
            Inner::Mock => Ok(ProviderBackend::Mock(MockProvider::new())),
            Inner::Anthropic {
                base_url,
                model,
                auth,
                headers,
            } => {
                let provider = match auth {
                    Auth::ApiKey(key) => {
                        AnthropicProvider::with_api_key(base_url.as_str(), model, key, headers)?
                    }
                    Auth::Bearer(token) => AnthropicProvider::with_bearer_token(
                        base_url.as_str(),
                        model,
                        token,
                        headers,
                    )?,
                };
                Ok(ProviderBackend::Anthropic(provider))
            }
        }
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            Inner::Mock => formatter.write_str("ProviderConfig::Mock"),
            Inner::Anthropic { model, .. } => formatter
                .debug_struct("ProviderConfig::Anthropic")
                .field("model", model)
                .finish_non_exhaustive(),
        }
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_headers(raw: &str) -> Result<Vec<(Text, Text)>, ProviderConfigError> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let Some((name, value)) = line.split_once(':') else {
                return Err(ProviderConfigError::InvalidHeaderLine {
                    value: Text::from(line),
                });
            };
            Ok((Text::from(name.trim()), Text::from(value.trim())))
        })
        .collect()
}

/// Errors returned while configuring a provider.
#[derive(Debug, Error)]
pub(crate) enum ProviderConfigError {
    /// `AGNES_PROVIDER` held an unsupported value.
    #[error("unknown AGNES_PROVIDER value {value:?}; expected `mock` or `anthropic`")]
    UnknownProvider {
        /// The offending value.
        value: Text,
    },
    /// Anthropic was requested but neither credential variable was set.
    #[error("AGNES_PROVIDER=anthropic requires ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN")]
    MissingCredentials,
    /// The configured model id was invalid.
    #[error("invalid model id {value:?}: {source}")]
    InvalidModel {
        /// The offending value.
        value: Text,
        /// Why validation failed.
        #[source]
        source: ModelIdError,
    },
    /// The configured API key was invalid.
    #[error("invalid api key: {0}")]
    InvalidKey(#[source] ApiKeyError),
    /// A custom header line was not `Name: value`.
    #[error("invalid custom header line {value:?}")]
    InvalidHeaderLine {
        /// The offending line.
        value: Text,
    },
}

#[cfg(test)]
mod tests {
    use agnes_provider::{Provider, ProviderKind};

    use super::{ProviderConfig, ProviderConfigError};

    fn lookup<'a>(
        pairs: &'a [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn defaults_to_mock_without_credentials() {
        let config = ProviderConfig::from_lookup(lookup(&[])).unwrap();
        assert_eq!(config.build().unwrap().kind(), ProviderKind::Mock);
    }

    #[test]
    fn explicit_mock_wins_over_credentials() {
        let config = ProviderConfig::from_lookup(lookup(&[
            ("AGNES_PROVIDER", "mock"),
            ("ANTHROPIC_API_KEY", "sk-test"),
        ]))
        .unwrap();
        assert_eq!(config.build().unwrap().kind(), ProviderKind::Mock);
    }

    #[test]
    fn forced_anthropic_requires_credentials() {
        assert!(matches!(
            ProviderConfig::from_lookup(lookup(&[("AGNES_PROVIDER", "anthropic")])),
            Err(ProviderConfigError::MissingCredentials)
        ));
    }

    #[test]
    fn rejects_unknown_provider() {
        assert!(matches!(
            ProviderConfig::from_lookup(lookup(&[("AGNES_PROVIDER", "openai")])),
            Err(ProviderConfigError::UnknownProvider { .. })
        ));
    }

    #[test]
    fn api_key_selects_anthropic() {
        let config =
            ProviderConfig::from_lookup(lookup(&[("ANTHROPIC_API_KEY", "sk-test")])).unwrap();
        assert_eq!(config.build().unwrap().kind(), ProviderKind::Anthropic);
    }

    #[test]
    fn auth_token_selects_anthropic() {
        let config =
            ProviderConfig::from_lookup(lookup(&[("ANTHROPIC_AUTH_TOKEN", "sk-test")])).unwrap();
        assert_eq!(config.build().unwrap().kind(), ProviderKind::Anthropic);
    }

    #[test]
    fn invalid_model_is_reported() {
        assert!(matches!(
            ProviderConfig::from_lookup(lookup(&[
                ("ANTHROPIC_API_KEY", "sk-test"),
                ("AGNES_MODEL", "bad model"),
            ])),
            Err(ProviderConfigError::InvalidModel { .. })
        ));
    }
}
