//! Provider selection from the process environment.

use std::fmt;

use agnes_message::Text;
use agnes_provider::{
    AnthropicProvider, ApiKey, ApiKeyError, MockProvider, ModelId, ModelIdError, OpenAiProvider,
    ProviderBackend, ProviderError,
};
use thiserror::Error;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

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
    OpenAi {
        base_url: Text,
        model: ModelId,
        key: Option<ApiKey>,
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
    /// Reads provider configuration through `lookup`, which the CLI layers as
    /// flags, environment, then project file.
    ///
    /// Recognised keys:
    ///
    /// - `AGNES_PROVIDER`: `mock`, `anthropic`, or `openai` (optional)
    /// - `AGNES_MODEL`: model id for any provider (optional)
    /// - Anthropic: `ANTHROPIC_API_KEY` (sent as `x-api-key`),
    ///   `ANTHROPIC_AUTH_TOKEN` (sent as a bearer token),
    ///   `ANTHROPIC_BASE_URL` (defaults to `https://api.anthropic.com`),
    ///   `ANTHROPIC_MODEL` (defaults to `claude-opus-5-5`),
    ///   `ANTHROPIC_CUSTOM_HEADERS` (newline-separated `Name: value` lines)
    /// - OpenAI-compatible: `OPENAI_API_KEY` (optional bearer token),
    ///   `OPENAI_BASE_URL` (defaults to `https://api.openai.com/v1`),
    ///   `OPENAI_MODEL` (required unless `AGNES_MODEL` is set),
    ///   `OPENAI_CUSTOM_HEADERS` (newline-separated `Name: value` lines)
    ///
    /// When no Anthropic credential is present the mock provider is selected
    /// unless `AGNES_PROVIDER=anthropic` was set explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError`] for an unknown `AGNES_PROVIDER` value,
    /// explicitly requested Anthropic without credentials, `OpenAI` without a
    /// model, or an invalid model id, key, or header line.
    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ProviderConfigError> {
        let requested = lookup("AGNES_PROVIDER").as_deref().and_then(non_empty);
        match requested.as_deref() {
            Some("mock") => Ok(Self::mock()),
            Some("anthropic") => Self::from_anthropic(&lookup, AnthropicRequest::Explicit),
            Some("openai") => Self::from_openai(&lookup),
            Some(other) => Err(ProviderConfigError::UnknownProvider {
                value: Text::from(other),
            }),
            None => Self::from_anthropic(&lookup, AnthropicRequest::Implicit),
        }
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

    fn from_openai(lookup: &impl Fn(&str) -> Option<String>) -> Result<Self, ProviderConfigError> {
        let model_value = lookup("AGNES_MODEL")
            .as_deref()
            .and_then(non_empty)
            .or_else(|| lookup("OPENAI_MODEL").as_deref().and_then(non_empty))
            .ok_or(ProviderConfigError::MissingOpenAiModel)?;
        let model = ModelId::try_from(model_value.as_str()).map_err(|source| {
            ProviderConfigError::InvalidModel {
                value: Text::from(model_value),
                source,
            }
        })?;
        let base_url = lookup("OPENAI_BASE_URL")
            .as_deref()
            .and_then(non_empty)
            .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
        let key = match lookup("OPENAI_API_KEY").as_deref().and_then(non_empty) {
            Some(key) => Some(ApiKey::try_from(key).map_err(ProviderConfigError::InvalidKey)?),
            None => None,
        };
        let headers = lookup("OPENAI_CUSTOM_HEADERS")
            .map(|raw| parse_headers(&raw))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            inner: Inner::OpenAi {
                base_url: Text::from(base_url),
                model,
                key,
                headers,
            },
        })
    }

    /// Builds the selected provider.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when a remote backend cannot be built, for
    /// example because its base URL or an extra header is invalid.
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
            Inner::OpenAi {
                base_url,
                model,
                key,
                headers,
            } => {
                let provider = match key {
                    Some(key) => {
                        OpenAiProvider::with_api_key(base_url.as_str(), model, key, headers)?
                    }
                    None => OpenAiProvider::without_auth(base_url.as_str(), model, headers)?,
                };
                Ok(ProviderBackend::OpenAi(provider))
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
            Inner::OpenAi { model, .. } => formatter
                .debug_struct("ProviderConfig::OpenAi")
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
    #[error(
        "The AGNES_PROVIDER value {value:?} is unknown; expected `mock`, `anthropic`, or `openai`."
    )]
    UnknownProvider {
        /// The offending value.
        value: Text,
    },
    /// Anthropic was requested but neither credential variable was set.
    #[error("AGNES_PROVIDER=anthropic requires ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN.")]
    MissingCredentials,
    /// `OpenAI` was requested without any model id.
    #[error("AGNES_PROVIDER=openai requires OPENAI_MODEL or AGNES_MODEL.")]
    MissingOpenAiModel,
    /// The configured model id was invalid.
    #[error("The model id {value:?} is invalid.")]
    InvalidModel {
        /// The offending value.
        value: Text,
        /// Why validation failed.
        #[source]
        source: ModelIdError,
    },
    /// The configured API key was invalid.
    #[error("The API key is invalid.")]
    InvalidKey(#[source] ApiKeyError),
    /// A custom header line was not `Name: value`.
    #[error("The custom header line {value:?} is invalid.")]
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
            ProviderConfig::from_lookup(lookup(&[("AGNES_PROVIDER", "bedrock")])),
            Err(ProviderConfigError::UnknownProvider { .. })
        ));
    }

    #[test]
    fn openai_requires_a_model() {
        assert!(matches!(
            ProviderConfig::from_lookup(lookup(&[("AGNES_PROVIDER", "openai")])),
            Err(ProviderConfigError::MissingOpenAiModel)
        ));
    }

    #[test]
    fn openai_builds_with_or_without_a_key() {
        let with_key = ProviderConfig::from_lookup(lookup(&[
            ("AGNES_PROVIDER", "openai"),
            ("OPENAI_MODEL", "gpt-test"),
            ("OPENAI_API_KEY", "sk-test"),
        ]))
        .unwrap();
        assert_eq!(with_key.build().unwrap().kind(), ProviderKind::OpenAi);

        let local = ProviderConfig::from_lookup(lookup(&[
            ("AGNES_PROVIDER", "openai"),
            ("OPENAI_MODEL", "local-model"),
            ("OPENAI_BASE_URL", "http://localhost:11434/v1"),
        ]))
        .unwrap();
        assert_eq!(local.build().unwrap().kind(), ProviderKind::OpenAi);
    }

    #[test]
    fn agnes_model_overrides_the_provider_default() {
        let config = ProviderConfig::from_lookup(lookup(&[
            ("AGNES_PROVIDER", "openai"),
            ("OPENAI_MODEL", "gpt-test"),
            ("AGNES_MODEL", "gpt-other"),
        ]))
        .unwrap();
        assert_eq!(config.build().unwrap().model().as_str(), "gpt-other");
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
        let error = ProviderConfig::from_lookup(lookup(&[
            ("ANTHROPIC_API_KEY", "sk-test"),
            ("AGNES_MODEL", "bad model"),
        ]))
        .expect_err("the model id is invalid");
        assert!(matches!(error, ProviderConfigError::InvalidModel { .. }));
        assert_eq!(error.to_string(), "The model id \"bad model\" is invalid.");
        assert!(std::error::Error::source(&error).is_some());
    }
}
