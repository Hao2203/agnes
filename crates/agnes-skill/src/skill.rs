use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use agnes_message::Text;

use crate::{SkillError, SkillName, frontmatter};

/// Largest `SKILL.md` file accepted, in bytes.
pub const MAX_SKILL_BYTES: usize = 64 * 1024;

/// Largest accepted skill description, in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 1024;

/// One parsed skill: its name, description, Markdown body, and source directory.
///
/// A skill loaded from disk remembers an absolute root directory so callers
/// can point the model at supporting files. A skill imported from a string has
/// no root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    name: SkillName,
    description: Text,
    body: Text,
    root: Option<PathBuf>,
}

impl Skill {
    /// Loads a skill from a directory or a Markdown file.
    ///
    /// A directory must contain `SKILL.md`; a file is read directly. When the
    /// frontmatter omits `name`, the directory name or file stem is used.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when the path cannot be read, the frontmatter or
    /// body is invalid, the declared name does not match its directory, or the
    /// file exceeds [`MAX_SKILL_BYTES`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SkillError> {
        let path = path.as_ref();
        let location = text_of(path);
        let metadata = fs::metadata(path).map_err(|error| io_error(path, error))?;

        let (skill_file, file_metadata, fallback_name, root) = if metadata.is_dir() {
            let skill_file = path.join("SKILL.md");
            let file_metadata = match fs::metadata(&skill_file) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(SkillError::MissingSkillFile { location });
                }
                Err(error) => return Err(io_error(&skill_file, error)),
            };
            if !file_metadata.is_file() {
                return Err(SkillError::MissingSkillFile { location });
            }
            let root = absolute(path)?;
            (
                skill_file,
                file_metadata,
                path_name(path, false),
                Some(root),
            )
        } else if metadata.is_file() {
            let root = absolute(path)?.parent().map(Path::to_path_buf);
            let fallback_name = match path.file_name().and_then(|name| name.to_str()) {
                Some("SKILL.md") => path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .map(str::to_owned),
                _ => path_name(path, true),
            };
            (path.to_path_buf(), metadata, fallback_name, root)
        } else {
            return Err(SkillError::NotAFileOrDirectory { location });
        };

        let file_location = text_of(&skill_file);
        if file_metadata.len() > MAX_SKILL_BYTES as u64 {
            return Err(SkillError::TooLarge {
                location: file_location,
                limit: MAX_SKILL_BYTES,
            });
        }
        let bytes = fs::read(&skill_file).map_err(|error| io_error(&skill_file, error))?;
        let content = String::from_utf8(bytes).map_err(|error| SkillError::NotUtf8 {
            location: file_location.clone(),
            message: Text::from(error.to_string()),
        })?;
        Self::parse(&content, &file_location, fallback_name, root)
    }

    /// Parses a skill from raw `SKILL.md` content.
    ///
    /// Because there is no path to fall back to, the frontmatter must declare
    /// a `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when the frontmatter or body is invalid or the
    /// content exceeds [`MAX_SKILL_BYTES`].
    pub fn from_markdown(raw: &str) -> Result<Self, SkillError> {
        if raw.len() > MAX_SKILL_BYTES {
            return Err(SkillError::TooLarge {
                location: Text::from("<inline>"),
                limit: MAX_SKILL_BYTES,
            });
        }
        Self::parse(raw, &Text::from("<inline>"), None, None)
    }

    fn parse(
        raw: &str,
        location: &Text,
        fallback_name: Option<String>,
        root: Option<PathBuf>,
    ) -> Result<Self, SkillError> {
        let parsed = frontmatter::parse(raw, location)?;
        let name = match parsed.name {
            Some(declared) => {
                let name = SkillName::try_from(declared.as_str()).map_err(|source| {
                    SkillError::InvalidName {
                        name: Text::from(declared),
                        source,
                    }
                })?;
                if let Some(fallback) = fallback_name
                    && name.as_str() != fallback
                {
                    return Err(SkillError::NameMismatch {
                        declared: name,
                        directory: Text::from(fallback),
                    });
                }
                name
            }
            None => {
                let Some(fallback) = fallback_name else {
                    return Err(SkillError::MissingName {
                        location: location.clone(),
                    });
                };
                SkillName::try_from(fallback.as_str()).map_err(|source| {
                    SkillError::InvalidName {
                        name: Text::from(fallback),
                        source,
                    }
                })?
            }
        };
        Ok(Self {
            name,
            description: parsed.description,
            body: parsed.body,
            root,
        })
    }

    /// The validated skill name.
    #[must_use]
    pub fn name(&self) -> &SkillName {
        &self.name
    }

    /// The one-line description shown to the model.
    #[must_use]
    pub fn description(&self) -> &str {
        self.description.as_str()
    }

    /// The Markdown instructions loaded when the skill is invoked.
    #[must_use]
    pub fn body(&self) -> &str {
        self.body.as_str()
    }

    /// The absolute directory holding supporting files, when loaded from disk.
    #[must_use]
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }
}

impl FromStr for Skill {
    type Err = SkillError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_markdown(value)
    }
}

fn path_name(path: &Path, stem: bool) -> Option<String> {
    let name = if stem {
        path.file_stem()
    } else {
        path.file_name()
    }?;
    name.to_str().map(str::to_owned)
}

fn absolute(path: &Path) -> Result<PathBuf, SkillError> {
    std::path::absolute(path).map_err(|error| io_error(path, error))
}

fn text_of(path: &Path) -> Text {
    Text::from(path.display().to_string())
}

fn io_error(path: &Path, error: io::Error) -> SkillError {
    SkillError::Io {
        location: text_of(path),
        source: error,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::SkillError;

    use super::{MAX_SKILL_BYTES, Skill};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_root() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("agnes-skill-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_file(root: &Path, directory: &str, file: &str, content: &str) -> PathBuf {
        let directory = root.join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(file);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn opens_a_directory_and_defaults_the_name() {
        let root = temp_root();
        let path = write_file(
            &root,
            "demo",
            "SKILL.md",
            "---\ndescription: Does things.\n---\nBody.\n",
        );
        let skill = Skill::open(path.parent().unwrap()).unwrap();
        assert_eq!(skill.name().as_str(), "demo");
        assert_eq!(skill.description(), "Does things.");
        assert_eq!(skill.body(), "Body.");
        assert!(skill.root().unwrap().is_absolute());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn opens_a_markdown_file_and_uses_the_stem() {
        let root = temp_root();
        let path = write_file(
            &root,
            "files",
            "demo.md",
            "---\ndescription: Does things.\n---\nBody.",
        );
        let skill = Skill::open(&path).unwrap();
        assert_eq!(skill.name().as_str(), "demo");
        assert_eq!(skill.root().unwrap(), root.join("files").as_path());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parses_inline_skills() {
        let skill =
            Skill::from_markdown("---\nname: demo\ndescription: Does things.\n---\nBody.").unwrap();
        assert_eq!(skill.name().as_str(), "demo");
        assert!(skill.root().is_none());
        let parsed: Skill = "---\nname: demo\ndescription: Does things.\n---\nBody."
            .parse()
            .unwrap();
        assert_eq!(parsed, skill);
    }

    #[test]
    fn rejects_a_name_that_differs_from_the_directory() {
        let root = temp_root();
        let path = write_file(
            &root,
            "demo",
            "SKILL.md",
            "---\nname: other\ndescription: Does things.\n---\nBody.",
        );
        assert!(matches!(
            Skill::open(path.parent().unwrap()),
            Err(SkillError::NameMismatch { .. })
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_an_invalid_directory_name_without_a_frontmatter_name() {
        let root = temp_root();
        let path = write_file(
            &root,
            "Demo",
            "SKILL.md",
            "---\ndescription: Does things.\n---\nBody.",
        );
        assert!(matches!(
            Skill::open(path.parent().unwrap()),
            Err(SkillError::InvalidName { .. })
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn requires_a_name_for_strings() {
        assert!(matches!(
            Skill::from_markdown("---\ndescription: Does things.\n---\nBody."),
            Err(SkillError::MissingName { .. })
        ));
    }

    #[test]
    fn rejects_directories_without_a_skill_file() {
        let root = temp_root();
        let directory = root.join("empty");
        std::fs::create_dir_all(&directory).unwrap();
        assert!(matches!(
            Skill::open(&directory),
            Err(SkillError::MissingSkillFile { .. })
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_oversized_files() {
        let root = temp_root();
        let content = vec![b'x'; MAX_SKILL_BYTES + 1];
        let directory = root.join("large");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("SKILL.md");
        std::fs::write(&path, &content).unwrap();
        assert!(matches!(
            Skill::open(&directory),
            Err(SkillError::TooLarge { .. })
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_missing_paths_and_exposes_the_io_source() {
        match Skill::open("/definitely/not/here/agnes-skill") {
            Err(SkillError::Io { source, .. }) => {
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn opens_a_skill_file_with_its_directory_name() {
        let root = temp_root();
        let path = write_file(
            &root,
            "demo",
            "SKILL.md",
            "---\nname: demo\ndescription: Does things.\n---\nBody.",
        );
        let skill = Skill::open(&path).unwrap();
        assert_eq!(skill.name().as_str(), "demo");
        assert_eq!(skill.root().unwrap(), root.join("demo").as_path());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn defaults_a_skill_file_to_its_directory_name() {
        let root = temp_root();
        let path = write_file(
            &root,
            "demo",
            "SKILL.md",
            "---\ndescription: Does things.\n---\nBody.",
        );
        let skill = Skill::open(&path).unwrap();
        assert_eq!(skill.name().as_str(), "demo");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_oversized_inline_content() {
        let content = "x".repeat(MAX_SKILL_BYTES + 1);
        assert!(matches!(
            Skill::from_markdown(&content),
            Err(SkillError::TooLarge { .. })
        ));
    }
}
