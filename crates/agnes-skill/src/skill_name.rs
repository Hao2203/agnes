use std::{fmt, str::FromStr};

use cold_string::ArcColdString;
use thiserror::Error;

/// A skill name accepted by the model provider.
///
/// Names are 1–64 bytes long, consist of ASCII lowercase letters, digits, and
/// hyphens, and never start or end with a hyphen.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillName(ArcColdString);

impl SkillName {
    /// Maximum accepted length in bytes.
    pub const MAX_LEN: usize = 64;

    /// Returns the name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<&str> for SkillName {
    type Error = SkillNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(SkillNameError::Empty);
        }
        if value.len() > Self::MAX_LEN {
            return Err(SkillNameError::TooLong {
                max: Self::MAX_LEN,
                len: value.len(),
            });
        }
        if let Some((index, ch)) = value
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || *ch == '-'))
        {
            return Err(SkillNameError::InvalidChar { ch, index });
        }
        if value.starts_with('-') || value.ends_with('-') {
            return Err(SkillNameError::EdgeHyphen);
        }
        Ok(Self(ArcColdString::new(value)))
    }
}

impl TryFrom<Box<str>> for SkillName {
    type Error = SkillNameError;

    fn try_from(value: Box<str>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_ref())
    }
}

impl TryFrom<String> for SkillName {
    type Error = SkillNameError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl FromStr for SkillName {
    type Err = SkillNameError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl fmt::Display for SkillName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for SkillName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Errors returned when a [`SkillName`] fails validation.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SkillNameError {
    /// The name was empty.
    #[error("The skill name is empty.")]
    Empty,
    /// The name exceeded [`SkillName::MAX_LEN`].
    #[error("The skill name is {len} bytes, above the maximum of {max} bytes.")]
    TooLong {
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The name contained a character outside the accepted set.
    #[error("The skill name contains invalid character {ch:?} at byte {index}.")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
    /// The name started or ended with a hyphen.
    #[error("The skill name must not start or end with a hyphen.")]
    EdgeHyphen,
}

#[cfg(test)]
mod tests {
    use super::SkillName;

    #[test]
    fn accepts_lowercase_kebab_names() {
        let name = SkillName::try_from("code-review-2").unwrap();
        assert_eq!(name.as_str(), "code-review-2");
    }

    #[test]
    fn rejects_empty_names() {
        assert!(SkillName::try_from("").is_err());
    }

    #[test]
    fn rejects_overlong_names() {
        let value = "a".repeat(SkillName::MAX_LEN + 1);
        assert!(SkillName::try_from(value).is_err());
    }

    #[test]
    fn rejects_uppercase_and_whitespace() {
        assert!(SkillName::try_from("Code-review").is_err());
        assert!(SkillName::try_from("code review").is_err());
    }

    #[test]
    fn rejects_edge_hyphens() {
        assert!(SkillName::try_from("-code").is_err());
        assert!(SkillName::try_from("code-").is_err());
    }
}
