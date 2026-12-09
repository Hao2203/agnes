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
