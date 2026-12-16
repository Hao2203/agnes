use std::fmt;

use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;

/// A bearer credential accepted by a provider.
///
/// The value is stored in a [`SecretString`], so it is wiped on drop and never
/// shown by [`Debug`]: `ApiKey` prints as `ApiKey(***)`. Read the raw value
/// through [`ExposeSecret`] only where it is sent to the provider.
#[derive(Clone)]
pub struct ApiKey(SecretString);

impl ApiKey {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 4096;
}

impl ExposeSecret<str> for ApiKey {
    fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }
}

impl PartialEq for ApiKey {
    fn eq(&self, other: &Self) -> bool {
        self.expose_secret() == other.expose_secret()
    }
}

impl Eq for ApiKey {}

impl TryFrom<&str> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        validate(value)?;
        Ok(Self(SecretString::from(value)))
    }
}

impl TryFrom<Box<str>> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        validate(value.as_ref())?;
        Ok(Self(SecretString::from(value)))
    }
}

impl TryFrom<String> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate(value.as_str())?;
        Ok(Self(SecretString::from(value)))
    }
}

fn validate(value: &str) -> Result<(), ApiKeyError> {
    if value.is_empty() {
        return Err(ApiKeyError::Empty);
    }
    if value.len() > ApiKey::MAX_LEN {
        return Err(ApiKeyError::TooLong {
            max: ApiKey::MAX_LEN,
            len: value.len(),
        });
    }
    if let Some((index, ch)) = value.char_indices().find(|(_, ch)| !ch.is_ascii_graphic()) {
        return Err(ApiKeyError::InvalidChar { ch, index });
    }
    Ok(())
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
    #[error("The API key is empty.")]
    Empty,
    /// The key exceeded [`ApiKey::MAX_LEN`].
    #[error("The API key is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The key contained a non-printable character.
    #[error("The API key contains an invalid character at byte {index}.")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::{ApiKey, ApiKeyError};

    #[test]
    fn debug_never_prints_the_key() {
        let key = ApiKey::try_from("sk-secret").unwrap();
        assert_eq!(format!("{key:?}"), "ApiKey(***)");
    }

    #[test]
    fn exposes_the_key_only_on_request() {
        let key = ApiKey::try_from("sk-secret").unwrap();
        assert_eq!(key.expose_secret(), "sk-secret");
    }

    #[test]
    fn rejects_non_graphic_characters() {
        assert!(matches!(
            ApiKey::try_from("sk secret"),
            Err(ApiKeyError::InvalidChar { .. })
        ));
    }
}
