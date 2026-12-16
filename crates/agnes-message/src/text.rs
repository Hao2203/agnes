use std::fmt;

use cold_string::ArcColdString;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize, Serializer};

/// Immutable text content.
///
/// Clones are cheap and share the backing allocation. The concrete
/// representation is private; callers only see `&str`.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Text(ArcColdString);

impl fmt::Debug for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl Text {
    /// Creates a text value from any string-like input.
    #[must_use]
    pub fn new(value: impl AsRef<str>) -> Self {
        Self(ArcColdString::new(value))
    }

    /// Returns the text as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns `true` when the text has no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.as_str().is_empty()
    }

    pub(crate) fn from_arc(value: ArcColdString) -> Self {
        Self(value)
    }
}

impl From<&str> for Text {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for Text {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<Box<str>> for Text {
    fn from(value: Box<str>) -> Self {
        Self::new(value.as_ref())
    }
}

impl fmt::Display for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for Text {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Box::<str>::deserialize(deserializer)?;
        Ok(Self::new(value.as_ref()))
    }
}
