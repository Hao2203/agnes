use std::{fmt, str::FromStr};

use cold_string::ArcColdString;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

/// A tool name accepted by the model provider.
///
/// Names are 1–64 bytes long and may contain only ASCII letters, digits,
/// underscores, and hyphens.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolName(ArcColdString);

impl ToolName {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 64;

    /// Returns the name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<&str> for ToolName {
    type Error = ToolNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(ToolNameError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(ToolNameError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        if let Some((index, ch)) = value
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-'))
        {
            return Err(ToolNameError::InvalidChar { ch, index });
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for ToolName {
    type Error = ToolNameError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for ToolName {
    type Error = ToolNameError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl FromStr for ToolName {
    type Err = ToolNameError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl fmt::Display for ToolName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for ToolName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for ToolName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ToolName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Box::<str>::deserialize(deserializer)?;
        Self::try_from(value.as_ref()).map_err(de::Error::custom)
    }
}

/// Errors returned when a [`ToolName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolNameError {
    /// The name was empty.
    #[error("The tool name is empty.")]
    Empty,
    /// The name exceeded [`ToolName::MAX_LEN`].
    #[error("The tool name is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The name contained a character outside the accepted set.
    #[error("The tool name contains invalid character {ch:?} at byte {index}.")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}
