use std::fmt;

use cold_string::ArcColdString;
use thiserror::Error;

/// A bearer credential accepted by a provider.
///
/// The value is never shown by [`Debug`]: `ApiKey` prints as `ApiKey(***)`.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(ArcColdString);

impl ApiKey {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 4096;

    /// Returns the key as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<&str> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(ApiKeyError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(ApiKeyError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        if let Some((index, ch)) = value.char_indices().find(|(_, ch)| !ch.is_ascii_graphic()) {
            return Err(ApiKeyError::InvalidChar { ch, index });
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiKey(***)")
    }
}

/// Errors returned when an [`ApiKey`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApiKeyError {
    /// The key was empty.
    #[error("api key is empty")]
    Empty,
    /// The key exceeded [`ApiKey::MAX_LEN`].
    #[error("api key is {len} bytes, maximum is {max}")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The key contained a non-printable character.
    #[error("api key contains invalid character at byte {index}")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}
