use cold_string::ArcColdString;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

/// The identifier of the model a provider should call.
///
/// Model identifiers are provider-defined; this type only rejects empty,
/// over-long, or whitespace-containing values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelId(ArcColdString);

impl ModelId {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 256;

    /// The model used when none is configured.
    pub const DEFAULT: &'static str = "claude-opus-5-5";

    /// Returns the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Default for ModelId {
    fn default() -> Self {
        Self::try_from(Self::DEFAULT).expect("the default model id is valid")
    }
}

impl TryFrom<&str> for ModelId {
    type Error = ModelIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(ModelIdError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(ModelIdError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        if let Some((index, ch)) = value
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || ch.is_control())
        {
            return Err(ModelIdError::InvalidChar { ch, index });
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for ModelId {
    type Error = ModelIdError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for ModelId {
    type Error = ModelIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl AsRef<str> for ModelId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for ModelId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ModelId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Box::<str>::deserialize(deserializer)?;
        Self::try_from(value.as_ref()).map_err(de::Error::custom)
    }
}

/// Errors returned when a [`ModelId`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelIdError {
    /// The identifier was empty.
    #[error("The model id is empty.")]
    Empty,
    /// The identifier exceeded [`ModelId::MAX_LEN`].
    #[error("The model id is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The identifier contained whitespace or a control character.
    #[error("The model id contains invalid character {ch:?} at byte {index}.")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}
