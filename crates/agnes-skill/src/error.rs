use agnes_message::Text;
use thiserror::Error;

use crate::skill_name::{SkillName, SkillNameError};

/// Failures returned while constructing or discovering a [`Skill`](crate::Skill).
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum SkillError {
    /// Reading a path failed.
    #[error("failed to access {location}: {source}")]
    Io {
        /// Path or source label involved.
        location: Text,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The skill file was not valid UTF-8.
    #[error("{location} is not valid UTF-8: {source}")]
    NotUtf8 {
        /// Path or source label involved.
        location: Text,
        /// The decoding failure.
        #[source]
        source: anyhow::Error,
    },
    /// The path was neither a file nor a directory.
    #[error("{location} is not a file or directory")]
    NotAFileOrDirectory {
        /// Path involved.
        location: Text,
    },
    /// A skill directory did not contain `SKILL.md`.
    #[error("{location} contains no SKILL.md")]
    MissingSkillFile {
        /// Directory involved.
        location: Text,
    },
    /// The file did not start with a `---` frontmatter block.
    #[error("{location} has no `---` frontmatter block")]
    MissingFrontmatter {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter block never closed.
    #[error("{location} has an unterminated frontmatter block")]
    UnterminatedFrontmatter {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter was not valid YAML for the expected fields.
    #[error("invalid frontmatter in {location}: {source}")]
    MalformedFrontmatter {
        /// Path or source label involved.
        location: Text,
        /// The deserialization failure.
        #[source]
        source: anyhow::Error,
    },
    /// The frontmatter omitted a `name` and no path name was available.
    #[error("missing name in {location}")]
    MissingName {
        /// Path or source label involved.
        location: Text,
    },
    /// The frontmatter omitted a `description`, or it was blank.
    #[error("missing description in {location}")]
    MissingDescription {
        /// Path or source label involved.
        location: Text,
    },
    /// The description exceeded the accepted size.
    #[error("description in {location} is {len} bytes, maximum is {max}")]
    DescriptionTooLong {
        /// Path or source label involved.
        location: Text,
        /// Maximum accepted length.
        max: usize,
        /// Actual length.
        len: usize,
    },
    /// The Markdown body was blank.
    #[error("skill body in {location} is empty")]
    EmptyBody {
        /// Path or source label involved.
        location: Text,
    },
    /// The skill file exceeded the accepted size.
    #[error("{location} is larger than the {limit} byte limit")]
    TooLarge {
        /// Path involved.
        location: Text,
        /// The byte limit that was exceeded.
        limit: usize,
    },
    /// The declared name was not a valid [`SkillName`].
    #[error("invalid skill name {name:?}: {source}")]
    InvalidName {
        /// The offending name.
        name: Text,
        /// Why validation failed.
        #[source]
        source: SkillNameError,
    },
    /// The declared name did not match the directory or file name.
    #[error("skill name {declared} does not match its directory or file name {directory:?}")]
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
    #[error("duplicate skill name `{name}`")]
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
    #[error("failed to read directory {path}: {source}")]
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
