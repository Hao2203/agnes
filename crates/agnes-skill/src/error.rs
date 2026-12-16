use std::error::Error as StdError;

use agnes_message::Text;
use thiserror::Error;

use crate::skill_name::{SkillName, SkillNameError};

/// Failures returned while constructing or discovering a [`Skill`](crate::Skill).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SkillError {
    /// Reading a path failed.
    #[error("The skill at {location} could not be accessed.")]
    Io {
        /// Path or source label involved.
        location: Text,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The skill file was not valid UTF-8.
    #[error("The skill at {location} is not valid UTF-8.")]
    NotUtf8 {
        /// Path or source label involved.
        location: Text,
        /// The decoding failure.
        #[source]
        source: std::string::FromUtf8Error,
    },
    /// The path was neither a file nor a directory.
    #[error("The skill path {location} is not a file or directory.")]
    NotAFileOrDirectory {
        /// Path involved.
        location: Text,
    },
    /// A skill directory did not contain `SKILL.md`.
    #[error("The skill directory {location} contains no SKILL.md.")]
    MissingSkillFile {
        /// Directory involved.
        location: Text,
    },
    /// The file did not start with a `---` frontmatter block.
    #[error("The skill at {location} has no `---` frontmatter block.")]
    MissingFrontmatter {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter block never closed.
    #[error("The skill at {location} has an unterminated frontmatter block.")]
    UnterminatedFrontmatter {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter was not valid YAML for the expected fields.
    #[error("The frontmatter in {location} is invalid.")]
    MalformedFrontmatter {
        /// Path or source label involved.
        location: Text,
        /// The deserialization failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// The frontmatter omitted a `name` and no path name was available.
    #[error("The skill at {location} is missing a name.")]
    MissingName {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter omitted a `description`, or it was blank.
    #[error("The skill at {location} is missing a description.")]
    MissingDescription {
        /// Path or source label involved.
        location: Text,
    },
    /// The description exceeded the accepted size.
    #[error("The description in {location} is {len} bytes, above the maximum of {max} bytes.")]
    DescriptionTooLong {
        /// Path or source label involved.
        location: Text,
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The Markdown body was blank.
    #[error("The skill body in {location} is empty.")]
    EmptyBody {
        /// Path or source label involved.
        location: Text,
    },
    /// The skill file exceeded the accepted size.
    #[error("The skill at {location} is larger than the {limit} byte limit.")]
    TooLarge {
        /// Path involved.
        location: Text,
        /// The byte limit that was exceeded.
        limit: usize,
    },
    /// The declared name was not a valid [`SkillName`].
    #[error("The skill name {name:?} is invalid.")]
    InvalidName {
        /// The offending name.
        name: Text,
        /// Why validation failed.
        #[source]
        source: SkillNameError,
    },
    /// The declared name did not match the directory or file name.
    #[error("The skill name {declared} does not match its directory or file name {directory:?}.")]
    NameMismatch {
        /// The name declared in the frontmatter.
        declared: SkillName,
        /// The directory or file name it must match.
        directory: Text,
    },
}

/// Failures returned while building a [`SkillSet`](crate::SkillSet).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SkillSetError {
    /// Two skills share the same name.
    #[error("The skill name `{name}` is duplicated.")]
    DuplicateName {
        /// The repeated name.
        name: SkillName,
    },
}

/// Failures returned while discovering skills under a directory.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum DiscoveryError {
    /// A skill root directory could not be read.
    #[error("The skill root directory {path} could not be read.")]
    ReadDir {
        /// Directory involved.
        path: Text,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// One discovered skill was invalid.
    #[error(transparent)]
    Skill(#[from] SkillError),
    /// The discovered names were not unique.
    #[error(transparent)]
    Set(#[from] SkillSetError),
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use agnes_message::Text;

    use super::SkillError;

    #[test]
    fn display_omits_the_source_and_source_keeps_it() {
        let error = SkillError::Io {
            location: Text::from("demo/SKILL.md"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
        };
        assert_eq!(
            error.to_string(),
            "The skill at demo/SKILL.md could not be accessed."
        );
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("missing")
        );
    }
}
