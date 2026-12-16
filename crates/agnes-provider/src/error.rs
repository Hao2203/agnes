use std::error::Error as StdError;
use std::time::Duration;

use agnes_message::{Text, ToolIdError, ToolNameError};
use thiserror::Error;

/// Failures reported by a [`Provider`](crate::Provider).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ProviderError {
    /// The provider answered with a non-success HTTP status.
    #[error("The provider returned HTTP {status}: {body}.")]
    Status {
        /// The HTTP status code.
        status: u16,
        /// The response body, truncated for display.
        body: Text,
        /// Delay requested by a `Retry-After` header, when one was present.
        retry_after: Option<Duration>,
    },
    /// The HTTP request failed before a response arrived.
    #[error("The provider transport failed.")]
    Transport {
        /// The underlying transport failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// The configured base URL could not be turned into a request URL.
    #[error("The base URL {value:?} is invalid.")]
    InvalidBaseUrl {
        /// The offending value.
        value: Text,
    },
    /// A custom HTTP header could not be parsed.
    #[error("The HTTP header {value:?} is invalid.")]
    InvalidHeader {
        /// The offending header line.
        value: Text,
    },
    /// The provider response did not match the expected shape.
    #[error("The provider response could not be decoded: {message}.")]
    MalformedResponse {
        /// Description of the shape violation.
        message: Text,
    },
    /// The provider response contained invalid JSON.
    #[error("The provider returned invalid JSON.")]
    InvalidJson {
        /// The decoding failure.
        #[source]
        source: serde_json::Error,
    },
    /// The provider stream contained invalid UTF-8.
    #[error("The provider stream is not valid UTF-8.")]
    InvalidUtf8 {
        /// The UTF-8 decoding failure.
        #[source]
        source: std::str::Utf8Error,
    },
    /// The provider returned a malformed tool identifier.
    #[error("The provider returned an invalid tool id.")]
    InvalidToolId {
        /// Why the identifier was rejected.
        #[source]
        source: ToolIdError,
    },
    /// The provider returned a malformed tool name.
    #[error("The provider returned an invalid tool name.")]
    InvalidToolName {
        /// Why the name was rejected.
        #[source]
        source: ToolNameError,
    },
    /// A streaming response failed or ended before the final event.
    #[error("The provider stream failed: {message}.")]
    Stream {
        /// The failure reported by the stream or decoder.
        message: Text,
    },
}

impl ProviderError {
    /// Whether retrying the failed request may succeed without changing the
    /// request.
    ///
    /// The classification is per-error only. A stream that already produced
    /// output must not be retried even though [`ProviderError::Stream`] is
    /// retryable here; the caller tracks whether any delta arrived.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Status { status, .. } => {
                matches!(*status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
            }
            Self::Transport { .. } | Self::Stream { .. } => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::Text;

    use super::ProviderError;

    #[test]
    fn classifies_retryable_failures() {
        let status = |code| ProviderError::Status {
            status: code,
            body: Text::from(""),
            retry_after: None,
        };
        for code in [408, 425, 429, 500, 502, 503, 504] {
            assert!(status(code).is_retryable(), "{code} should be retryable");
        }
        for code in [400, 401, 403, 404, 409, 422] {
            assert!(
                !status(code).is_retryable(),
                "{code} should not be retryable"
            );
        }
        assert!(
            ProviderError::Transport {
                source: Box::new(std::io::Error::other("x"))
            }
            .is_retryable()
        );
        assert!(
            ProviderError::Stream {
                message: Text::from("x")
            }
            .is_retryable()
        );
        assert!(
            !ProviderError::MalformedResponse {
                message: Text::from("x")
            }
            .is_retryable()
        );
    }

    #[test]
    fn display_omits_the_source_and_source_keeps_it() {
        let error = ProviderError::Transport {
            source: Box::new(std::io::Error::other("offline")),
        };
        assert_eq!(error.to_string(), "The provider transport failed.");
        assert!(!error.to_string().contains("offline"));
        assert_eq!(
            std::error::Error::source(&error)
                .map(ToString::to_string)
                .as_deref(),
            Some("offline")
        );
    }
}
