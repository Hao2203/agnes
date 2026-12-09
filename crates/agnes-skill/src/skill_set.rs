use std::fs;
use std::io;
use std::path::Path;

use agnes_message::Text;

use crate::{DiscoveryError, Skill, SkillError, SkillName, SkillSetError};

/// An ordered collection of unique [`Skill`] values.
///
/// Ordering follows construction order; discovery orders each root by
/// directory name so catalogs and tool schemas are deterministic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillSet {
    skills: Vec<Skill>,
}

impl SkillSet {
    /// Builds a set, rejecting duplicate names.
    ///
    /// # Errors
    ///
    /// Returns [`SkillSetError::DuplicateName`] when two skills share a name.
    pub fn new(skills: impl IntoIterator<Item = Skill>) -> Result<Self, SkillSetError> {
        let mut set = Self::default();
        for skill in skills {
            if set
                .skills
                .iter()
                .any(|existing| existing.name() == skill.name())
            {
                return Err(SkillSetError::DuplicateName {
                    name: skill.name().clone(),
                });
            }
            set.skills.push(skill);
        }
        Ok(set)
    }

    /// Loads every skill directly under `root`.
    ///
    /// Only non-hidden subdirectories containing `SKILL.md` are considered;
    /// files and directories without a skill file are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoveryError`] when `root` cannot be read, a discovered
    /// skill is invalid, or two skills share a name.
    pub fn discover(root: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        let skills = collect_skills(root.as_ref())?;
        Ok(Self::new(skills)?)
    }

    /// Loads skills from several roots, in the given order.
    ///
    /// # Errors
    ///
    /// Same as [`SkillSet::discover`]; names must also be unique across roots.
    pub fn discover_all<P>(roots: impl IntoIterator<Item = P>) -> Result<Self, DiscoveryError>
    where
        P: AsRef<Path>,
    {
        let mut skills = Vec::new();
        for root in roots {
            skills.extend(collect_skills(root.as_ref())?);
        }
        Ok(Self::new(skills)?)
    }

    /// Looks up a skill by name.
    #[must_use]
    pub fn get(&self, name: &SkillName) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name() == name)
    }

    /// Iterates over the skills in set order.
    pub fn iter(&self) -> impl Iterator<Item = &Skill> {
        self.skills.iter()
    }

    /// Number of skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Returns `true` when no skills are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }
}

impl<'a> IntoIterator for &'a SkillSet {
    type Item = &'a Skill;
    type IntoIter = std::slice::Iter<'a, Skill>;

    fn into_iter(self) -> Self::IntoIter {
        self.skills.iter()
    }
}

impl IntoIterator for SkillSet {
    type Item = Skill;
    type IntoIter = std::vec::IntoIter<Skill>;

    fn into_iter(self) -> Self::IntoIter {
        self.skills.into_iter()
    }
}

fn collect_skills(root: &Path) -> Result<Vec<Skill>, DiscoveryError> {
    let entries = fs::read_dir(root).map_err(|error| read_dir_error(root, error))?;
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| read_dir_error(root, error))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| read_dir_error(root, error))?;
        if !file_type.is_dir() {
            continue;
        }
        let directory = entry.path();
        let skill_file = directory.join("SKILL.md");
        match fs::metadata(&skill_file) {
            Ok(metadata) if metadata.is_file() => directories.push(directory),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DiscoveryError::Skill(SkillError::Io {
                    location: Text::from(skill_file.display().to_string()),
                    source: error,
                }));
            }
        }
    }
    directories.sort();
    directories
        .into_iter()
        .map(Skill::open)
        .collect::<Result<Vec<_>, _>>()
        .map_err(DiscoveryError::from)
}

fn read_dir_error(root: &Path, error: io::Error) -> DiscoveryError {
    DiscoveryError::ReadDir {
        path: Text::from(root.display().to_string()),
        source: error,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{DiscoveryError, Skill, SkillError, SkillName, SkillSetError};

    use super::SkillSet;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_root() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agnes-skill-set-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_skill(root: &Path, directory: &str, frontmatter_name: Option<&str>) {
        let skill_dir = root.join(directory);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let name = frontmatter_name
            .map(|name| format!("name: {name}\n"))
            .unwrap_or_default();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\n{name}description: {directory} skill.\n---\nBody of {directory}.\n"),
        )
        .unwrap();
    }

    fn skill(name: &str) -> Skill {
        Skill::from_markdown(&format!(
            "---\nname: {name}\ndescription: {name} skill.\n---\nBody.\n"
        ))
        .unwrap()
    }

    #[test]
    fn rejects_duplicate_names() {
        assert!(matches!(
            SkillSet::new([skill("alpha"), skill("alpha")]),
            Err(SkillSetError::DuplicateName { .. })
        ));
    }

    #[test]
    fn looks_up_and_iterates_in_order() {
        let set = SkillSet::new([skill("beta"), skill("alpha")]).unwrap();
        assert_eq!(set.len(), 2);
        assert!(!set.is_empty());
        let name = SkillName::try_from("alpha").unwrap();
        assert_eq!(set.get(&name).unwrap().description(), "alpha skill.");
        let names: Vec<&str> = set.iter().map(|skill| skill.name().as_str()).collect();
        assert_eq!(names, ["beta", "alpha"]);
    }

    #[test]
    fn discovers_skill_directories_in_name_order() {
        let root = temp_root();
        write_skill(&root, "beta", None);
        write_skill(&root, "alpha", Some("alpha"));
        std::fs::write(root.join("notes.txt"), "not a skill").unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        write_skill(&root.join(".hidden"), "ignored", None);

        let set = SkillSet::discover(&root).unwrap();
        let names: Vec<&str> = set.iter().map(|skill| skill.name().as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reports_missing_roots_and_exposes_the_io_source() {
        let root = temp_root();
        let missing = root.join("missing");
        match SkillSet::discover(&missing) {
            Err(DiscoveryError::ReadDir { source, .. }) => {
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_empty_root_yields_an_empty_set() {
        let root = temp_root();
        let set = SkillSet::discover(&root).unwrap();
        assert!(set.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fails_when_a_discovered_skill_is_invalid() {
        let root = temp_root();
        write_skill(&root, "good", None);
        let broken = root.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("SKILL.md"), "not frontmatter").unwrap();

        assert!(matches!(
            SkillSet::discover(&root),
            Err(DiscoveryError::Skill(SkillError::MissingFrontmatter { .. }))
        ));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn discover_all_rejects_cross_root_duplicates() {
        let first = temp_root();
        let second = temp_root();
        write_skill(&first, "shared", None);
        write_skill(&second, "shared", None);

        assert!(matches!(
            SkillSet::discover_all([&first, &second]),
            Err(DiscoveryError::Set(SkillSetError::DuplicateName { .. }))
        ));

        std::fs::remove_dir_all(&first).unwrap();
        std::fs::remove_dir_all(&second).unwrap();
    }
}
