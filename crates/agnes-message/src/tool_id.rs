use std::{fmt, str::FromStr};

use cold_string::ArcColdString;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

/// An identifier assigned by the provider to a tool call.
///
/// The value is opaque; only its length and character class are constrained.
/// Valid identifiers are 1–128 printable ASCII bytes without whitespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolId(ArcColdString);

impl ToolId {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 128;

    /// Returns the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<&str> for ToolId {
    type Error = ToolIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(ToolIdError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(ToolIdError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        if let Some((index, ch)) = value.char_indices().find(|(_, ch)| !ch.is_ascii_graphic()) {
            return Err(ToolIdError::InvalidChar { ch, index });
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for ToolId {
    type Error = ToolIdError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for ToolId {
    type Error = ToolIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl FromStr for ToolId {
    type Err = ToolIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl fmt::Display for ToolId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for ToolId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for ToolId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ToolId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Box::<str>::deserialize(deserializer)?;
        Self::try_from(value.as_ref()).map_err(de::Error::custom)
    }
}

/// Errors returned when a [`ToolId`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolIdError {
    /// The identifier was empty.
    #[error("The tool id is empty.")]
    Empty,
    /// The identifier exceeded [`ToolId::MAX_LEN`].
    #[error("The tool id is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The identifier contained a non-graphic character.
    #[error("The tool id contains invalid character {ch:?} at byte {index}.")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}
