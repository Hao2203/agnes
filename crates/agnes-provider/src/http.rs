//! Shared HTTP helpers for the remote backends.

use std::time::Duration;

use agnes_message::Text;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};

use crate::ProviderError;

/// Connection and per-read timeout shared by the HTTP backends.
///
/// This is not a total deadline: a streamed response may run longer as long
/// as events keep arriving.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Largest provider error body kept for display.
pub(crate) const MAX_ERROR_BODY: usize = 8_192;

/// Builds the HTTP client used by a backend.
///
/// Hosts can build one client with [`default_client`] or their own
/// configuration and share it across providers and tenants.
///
/// # Errors
///
/// Returns [`ProviderError::Transport`] when the client cannot be built.
pub fn default_client() -> Result<Client, ProviderError> {
    Client::builder()
        .connect_timeout(REQUEST_TIMEOUT)
        .read_timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(transport_error)
}

/// Builds the HTTP client used by a backend when the host supplies none.
pub(crate) fn client() -> Result<Client, ProviderError> {
    default_client()
}

/// Parses a `Retry-After` delay in seconds.
///
/// Only the delay-seconds form is supported; HTTP-date values are ignored.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// Parses the caller's `Name: value` header pairs.
pub(crate) fn parse_headers(
    headers: Vec<(Text, Text)>,
) -> Result<Vec<(HeaderName, HeaderValue)>, ProviderError> {
    headers
        .into_iter()
        .map(|(name, value)| {
            let parsed_name = HeaderName::from_bytes(name.as_str().as_bytes()).map_err(|_| {
                ProviderError::InvalidHeader {
                    value: name.clone(),
                }
            })?;
            let parsed_value = HeaderValue::from_str(value.as_str()).map_err(|_| {
                ProviderError::InvalidHeader {
                    value: value.clone(),
                }
            })?;
            Ok((parsed_name, parsed_value))
        })
        .collect()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "passed to `Result::map_err`, which supplies the error by value"
)]
pub(crate) fn transport_error(error: reqwest::Error) -> ProviderError {
    ProviderError::Transport {
        message: Text::from(error.to_string()),
    }
}

/// Truncates `value` to at most `max` bytes on a character boundary.
pub(crate) fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::retry_after;

    #[test]
    fn parses_retry_after_seconds_only() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "7".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(7)));
    }

    #[test]
    fn ignores_http_date_retry_after() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers), None);
    }
}
