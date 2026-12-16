use std::{fmt, str::FromStr};

use cold_string::ArcColdString;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

use crate::Text;

/// Text destined for the model, used for system prompts and user turns.
///
/// Prompts must be non-empty and at most [`Prompt::MAX_LEN`] UTF-8 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Prompt(ArcColdString);

impl Prompt {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 1_048_576;

    /// Returns the prompt as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<&str> for Prompt {
    type Error = PromptError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(PromptError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(PromptError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for Prompt {
    type Error = PromptError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for Prompt {
    type Error = PromptError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl FromStr for Prompt {
    type Err = PromptError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl From<Prompt> for Text {
    fn from(prompt: Prompt) -> Self {
        Text::from_arc(prompt.0)
    }
}

impl fmt::Display for Prompt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for Prompt {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for Prompt {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Prompt {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Box::<str>::deserialize(deserializer)?;
        Self::try_from(value.as_ref()).map_err(de::Error::custom)
    }
}

/// Errors returned when a [`Prompt`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PromptError {
    /// The prompt was empty.
    #[error("The prompt is empty.")]
    Empty,
    /// The prompt exceeded [`Prompt::MAX_LEN`].
    #[error("The prompt is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
}
