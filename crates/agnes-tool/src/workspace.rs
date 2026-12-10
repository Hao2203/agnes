//! Filesystem roots a tool is allowed to touch.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use agnes_message::Text;

use crate::ToolError;

/// The canonical filesystem roots one or more tools may access.
///
/// A relative path is resolved against the first root. The roots are
/// canonicalized at construction, and every access is canonicalized again
/// before the containment check, so `..` components and symlinks cannot point
/// a tool outside the workspace.
///
/// Construction performs blocking filesystem calls and is meant to run once,
/// at startup.
///
/// This is a path policy, not a sandbox: a process that can replace a file
/// between resolution and use can still race it. Do not use it to contain
/// untrusted code.
#[derive(Debug, Clone)]
pub struct Workspace {
    roots: Vec<PathBuf>,
}

impl Workspace {
    /// Creates a workspace with one root.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when `root` cannot be canonicalized and
    /// [`ToolError::InvalidInput`] when it is not a directory.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, ToolError> {
        Self::with_roots([root])
    }

    /// Creates a workspace with several roots; the first is the default.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when a root cannot be canonicalized and
    /// [`ToolError::InvalidInput`] when a root is not a directory or the list
    /// is empty.
    pub fn with_roots<I, P>(roots: I) -> Result<Self, ToolError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut canonical = Vec::new();
        for root in roots {
            let root = root.as_ref();
            let resolved = std::fs::canonicalize(root).map_err(|error| io_error(root, error))?;
            if !resolved.is_dir() {
                return Err(ToolError::InvalidInput {
                    message: Text::from(format!(
                        "workspace root {} is not a directory",
                        root.display()
                    )),
                });
            }
            if !canonical.contains(&resolved) {
                canonical.push(resolved);
            }
        }
        if canonical.is_empty() {
            return Err(ToolError::InvalidInput {
                message: Text::from("a workspace needs at least one root"),
            });
        }
        Ok(Self { roots: canonical })
    }

    /// The canonical roots, with the default root first.
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The root relative paths are resolved against.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.roots[0]
    }

    /// Resolves an existing path for reading.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when the path cannot be canonicalized and
    /// [`ToolError::PathOutsideWorkspace`] when it resolves outside every
    /// root.
    pub fn resolve_read(&self, path: &Path) -> Result<PathBuf, ToolError> {
        let candidate = self.absolute(path);
        let resolved =
            std::fs::canonicalize(&candidate).map_err(|error| io_error(&candidate, error))?;
        if !self.is_within(&resolved) {
            return Err(outside(&candidate));
        }
        Ok(resolved)
    }

    /// Resolves a path for writing, which may not exist yet.
    ///
    /// The parent directory must exist and resolve inside the workspace. An
    /// existing target is canonicalized too, so a symlink cannot redirect the
    /// write outside the workspace.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when the parent cannot be canonicalized and
    /// [`ToolError::PathOutsideWorkspace`] when the target or its parent
    /// resolves outside every root.
    pub fn resolve_write(&self, path: &Path) -> Result<PathBuf, ToolError> {
        let candidate = self.absolute(path);
        match std::fs::canonicalize(&candidate) {
            Ok(resolved) => {
                if !self.is_within(&resolved) {
                    return Err(outside(&candidate));
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&candidate, error)),
        }
        let parent = candidate.parent().ok_or_else(|| ToolError::InvalidInput {
            message: Text::from(format!("{} does not name a file", candidate.display())),
        })?;
        let parent = std::fs::canonicalize(parent).map_err(|error| io_error(parent, error))?;
        if !self.is_within(&parent) {
            return Err(outside(&candidate));
        }
        let name = candidate
            .file_name()
            .ok_or_else(|| ToolError::InvalidInput {
                message: Text::from(format!("{} does not name a file", candidate.display())),
            })?;
        Ok(parent.join(name))
    }

    /// Returns `true` when `path` resolves inside a root.
    ///
    /// Missing paths return `false`.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        std::fs::canonicalize(path).is_ok_and(|resolved| self.is_within(&resolved))
    }

    /// Renders `path` relative to the root that contains it, when possible.
    #[must_use]
    pub fn relativize<'a>(&self, path: &'a Path) -> &'a Path {
        self.roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .unwrap_or(path)
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root().join(path)
        }
    }

    pub(crate) fn is_within(&self, resolved: &Path) -> bool {
        self.roots.iter().any(|root| resolved.starts_with(root))
    }
}

fn io_error(path: &Path, error: std::io::Error) -> ToolError {
    ToolError::Io {
        path: Text::from(path.display().to_string()),
        source: error,
    }
}

fn outside(path: &Path) -> ToolError {
    ToolError::PathOutsideWorkspace {
        path: Text::from(path.display().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::test_support::TempDir;

    use super::Workspace;

    #[test]
    fn reads_paths_inside_the_root() {
        let root = TempDir::new("workspace-read");
        root.write("notes.txt", "hello");
        let workspace = Workspace::new(root.path()).unwrap();

        let resolved = workspace.resolve_read(Path::new("notes.txt")).unwrap();

        assert_eq!(std::fs::read_to_string(resolved).unwrap(), "hello");
    }

    #[test]
    fn rejects_relative_escapes() {
        let root = TempDir::new("workspace-escape");
        let parent = root.path().parent().unwrap().to_path_buf();
        let outside = parent.join(format!("agnes-outside-{}.txt", std::process::id()));
        std::fs::write(&outside, "secret").unwrap();
        let workspace = Workspace::new(root.path()).unwrap();

        let escape = Path::new("../").join(outside.file_name().unwrap());
        let error = workspace.resolve_read(&escape).unwrap_err();

        assert!(matches!(
            error,
            crate::ToolError::PathOutsideWorkspace { .. }
        ));
        std::fs::remove_file(&outside).unwrap();
    }

    #[test]
    fn resolves_new_files_under_an_existing_parent() {
        let root = TempDir::new("workspace-write");
        let workspace = Workspace::new(root.path()).unwrap();

        let resolved = workspace.resolve_write(Path::new("new.txt")).unwrap();

        assert_eq!(
            resolved,
            root.path().canonicalize().unwrap().join("new.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_writing_through_a_symlink_that_leaves_the_root() {
        let root = TempDir::new("workspace-symlink");
        let outside = TempDir::new("workspace-symlink-outside");
        let target = outside.write("secret.txt", "secret");
        std::os::unix::fs::symlink(&target, root.path().join("link.txt")).unwrap();
        let workspace = Workspace::new(root.path()).unwrap();

        let error = workspace.resolve_write(Path::new("link.txt")).unwrap_err();

        assert!(matches!(
            error,
            crate::ToolError::PathOutsideWorkspace { .. }
        ));
    }
}
