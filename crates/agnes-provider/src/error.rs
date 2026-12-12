use std::time::Duration;

use agnes_message::Text;
use thiserror::Error;

/// Failures reported by a [`Provider`](crate::Provider).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ProviderError {
    /// The provider answered with a non-success HTTP status.
    #[error("provider returned HTTP {status}: {body}")]
    Status {
        /// The HTTP status code.
        status: u16,
        /// The response body, truncated for display.
        body: Text,
        /// Delay requested by a `Retry-After` header, when one was present.
        retry_after: Option<Duration>,
    },
    /// The HTTP request failed before a response arrived.
    #[error("transport error: {message}")]
    Transport {
        /// Description of the transport failure.
        message: Text,
    },
    /// The configured base URL could not be turned into a request URL.
    #[error("invalid base URL {value:?}")]
    InvalidBaseUrl {
        /// The offending value.
        value: Text,
    },
    /// A custom HTTP header could not be parsed.
    #[error("invalid HTTP header {value:?}")]
    InvalidHeader {
        /// The offending header line.
        value: Text,
    },
    /// The provider response did not match the expected shape.
    #[error("could not decode provider response: {message}")]
    MalformedResponse {
        /// The decoding failure.
        message: Text,
    },
    /// A streaming response failed or ended before the final event.
    #[error("provider stream failed: {message}")]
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
                message: Text::from("x")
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
}
