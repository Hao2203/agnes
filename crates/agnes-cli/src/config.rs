//! Layered CLI settings: flags override the environment, which overrides the
//! project file, which overrides defaults.

use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::Deserialize;

/// Agent output written when `--max-output` is not set.
///
/// Claude Code falls back to 32000 output tokens for model ids it does not
/// recognise; this CLI has no per-model table, so it uses that fallback.
pub(crate) const DEFAULT_MAX_OUTPUT: u32 = 32_000;

/// Context-window estimate used for warning thresholds.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u32 = 200_000;

/// Directory for workflow run logs, relative to the working directory unless
/// configured as an absolute path.
pub(crate) const DEFAULT_RUN_DIR: &str = ".agnes/runs";

/// How much the agent may change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PermissionMode {
    /// Read-only; mutating tools are denied.
    Plan,
    /// Read-only; alias for `plan`.
    ReadOnly,
    /// Writes inside the workspace are allowed; other mutating tools ask.
    #[default]
    WorkspaceWrite,
    /// Every tool is allowed without asking.
    Danger,
}

impl PermissionMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::Danger => "danger",
        }
    }
}

/// How the final answer is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OutputFormat {
    /// Stream assistant text; tool activity goes to stderr.
    #[default]
    Text,
    /// Print one JSON object for the turn.
    Json,
    /// Print one JSON event per line.
    StreamJson,
}

/// The project file, `.agnes/config.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileConfig {
    /// Model id.
    pub(crate) model: Option<String>,
    /// Provider backend name.
    pub(crate) provider: Option<String>,
    /// Base system prompt.
    pub(crate) system: Option<String>,
    /// Per-response output token budget.
    pub(crate) max_output: Option<u32>,
    /// Model round trips per turn.
    pub(crate) max_iterations: Option<usize>,
    /// Permission policy.
    pub(crate) permission_mode: Option<PermissionMode>,
    /// Output format.
    pub(crate) output_format: Option<OutputFormat>,
    /// Skill directories.
    pub(crate) skills: Vec<PathBuf>,
    /// Extra workspace roots.
    pub(crate) add_dirs: Vec<PathBuf>,
    /// Context-window estimate for the usage warning.
    pub(crate) context_window: Option<u32>,
    /// Directory for workflow run logs.
    pub(crate) run_dir: Option<PathBuf>,
    /// Whether the main agent gets the `Workflow` tool.
    pub(crate) workflows: Option<bool>,
}

/// Values supplied on the command line; `None` and empty mean "not set".
#[derive(Debug, Default)]
pub(crate) struct Overrides {
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) system: Option<String>,
    pub(crate) max_output: Option<u32>,
    pub(crate) max_iterations: Option<usize>,
    pub(crate) permission_mode: Option<PermissionMode>,
    pub(crate) output_format: Option<OutputFormat>,
    pub(crate) skills: Vec<PathBuf>,
    pub(crate) add_dirs: Vec<PathBuf>,
    pub(crate) context_window: Option<u32>,
    pub(crate) run_dir: Option<PathBuf>,
    pub(crate) workflows: bool,
}

/// Fully resolved settings.
#[derive(Debug)]
pub(crate) struct Settings {
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) system: Option<String>,
    pub(crate) max_output: u32,
    pub(crate) max_iterations: Option<usize>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) output_format: OutputFormat,
    pub(crate) skills: Vec<PathBuf>,
    pub(crate) add_dirs: Vec<PathBuf>,
    pub(crate) context_window: u32,
    pub(crate) run_dir: PathBuf,
    pub(crate) workflows: bool,
}

impl Settings {
    /// Resolves settings with the precedence flags > environment > file >
    /// defaults.
    ///
    /// # Errors
    ///
    /// Returns an error when an environment value cannot be parsed.
    pub(crate) fn resolve(
        overrides: &Overrides,
        file: &FileConfig,
        lookup: &impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let max_output = overrides
            .max_output
            .or(env_parsed(lookup, "AGNES_MAX_OUTPUT")?)
            .or(file.max_output)
            .unwrap_or(DEFAULT_MAX_OUTPUT);
        let max_iterations = overrides
            .max_iterations
            .or(env_parsed(lookup, "AGNES_MAX_ITERATIONS")?)
            .or(file.max_iterations);
        let permission_mode = match overrides.permission_mode {
            Some(mode) => mode,
            None => match env_string(lookup, "AGNES_PERMISSION_MODE") {
                Some(value) => parse_permission(&value)?,
                None => file.permission_mode.unwrap_or_default(),
            },
        };
        let output_format = match overrides.output_format {
            Some(format) => format,
            None => match env_string(lookup, "AGNES_OUTPUT_FORMAT") {
                Some(value) => parse_format(&value)?,
                None => file.output_format.unwrap_or_default(),
            },
        };
        let context_window = overrides
            .context_window
            .or(env_parsed(lookup, "AGNES_CONTEXT_WINDOW")?)
            .or(file.context_window)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let run_dir = overrides
            .run_dir
            .clone()
            .or_else(|| env_path(lookup, "AGNES_RUN_DIR"))
            .or_else(|| file.run_dir.clone())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR));

        Ok(Self {
            model: overrides
                .model
                .clone()
                .or_else(|| env_string(lookup, "AGNES_MODEL"))
                .or_else(|| env_string(lookup, "ANTHROPIC_MODEL"))
                .or_else(|| file.model.clone()),
            provider: overrides
                .provider
                .clone()
                .or_else(|| env_string(lookup, "AGNES_PROVIDER"))
                .or_else(|| file.provider.clone()),
            system: overrides
                .system
                .clone()
                .or_else(|| env_string(lookup, "AGNES_SYSTEM"))
                .or_else(|| file.system.clone()),
            max_output,
            max_iterations,
            permission_mode,
            output_format,
            skills: if overrides.skills.is_empty() {
                env_paths(lookup, "AGNES_SKILLS_DIRS").unwrap_or_else(|| file.skills.clone())
            } else {
                overrides.skills.clone()
            },
            add_dirs: if overrides.add_dirs.is_empty() {
                env_paths(lookup, "AGNES_ADD_DIRS").unwrap_or_else(|| file.add_dirs.clone())
            } else {
                overrides.add_dirs.clone()
            },
            context_window,
            run_dir,
            workflows: overrides.workflows || file.workflows.unwrap_or(false),
        })
    }

    /// Resolves the run-log directory against `cwd`.
    pub(crate) fn run_root(&self, cwd: &Path) -> PathBuf {
        if self.run_dir.is_absolute() {
            self.run_dir.clone()
        } else {
            cwd.join(&self.run_dir)
        }
    }

    /// Provides model and provider overrides to the provider builder while
    /// leaving credentials to the environment.
    pub(crate) fn lookup(&self, key: &str) -> Option<String> {
        match key {
            "AGNES_PROVIDER" => self.provider.clone().or_else(|| std::env::var(key).ok()),
            "AGNES_MODEL" | "ANTHROPIC_MODEL" => {
                self.model.clone().or_else(|| std::env::var(key).ok())
            }
            _ => std::env::var(key).ok(),
        }
    }
}

/// Loads the project file, if one applies.
///
/// An explicit path or `AGNES_CONFIG` must exist; the default
/// `.agnes/config.toml` is optional.
///
/// # Errors
///
/// Returns an error when a required file cannot be read or parsed.
pub(crate) fn load(
    explicit: Option<&Path>,
    cwd: &Path,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<(FileConfig, Option<PathBuf>)> {
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => env_string(lookup, "AGNES_CONFIG")
            .map(PathBuf::from)
            .or_else(|| find(cwd)),
    };
    let Some(path) = path else {
        return Ok((FileConfig::default(), None));
    };
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Could not read config {}.", path.display()))?;
    let config =
        toml::from_str(&raw).with_context(|| format!("Invalid config in {}.", path.display()))?;
    Ok((config, Some(path)))
}

/// Finds `.agnes/config.toml` at or above `start`.
pub(crate) fn find(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(directory) = current {
        let candidate = directory.join(".agnes").join("config.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = directory.parent();
    }
    None
}

fn env_string(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_parsed<T>(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Result<Option<T>>
where
    T: FromStr,
    T::Err: StdError + Send + Sync + 'static,
{
    env_string(lookup, key)
        .map(|value| {
            value
                .parse::<T>()
                .with_context(|| format!("The {key} value {value:?} is invalid."))
        })
        .transpose()
}

fn env_path(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<PathBuf> {
    env_string(lookup, key).map(PathBuf::from)
}

fn env_paths(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<Vec<PathBuf>> {
    let raw = lookup(key)?;
    if raw.trim().is_empty() {
        return Some(Vec::new());
    }
    Some(
        std::env::split_paths(&raw)
            .filter(|path| !path.as_os_str().is_empty())
            .collect(),
    )
}

fn parse_permission(value: &str) -> Result<PermissionMode> {
    match value {
        "plan" => Ok(PermissionMode::Plan),
        "read-only" => Ok(PermissionMode::ReadOnly),
        "workspace-write" => Ok(PermissionMode::WorkspaceWrite),
        "danger" => Ok(PermissionMode::Danger),
        other => bail!(
            "The AGNES_PERMISSION_MODE value {other:?} is invalid; expected plan, read-only, workspace-write, or danger."
        ),
    }
}

fn parse_format(value: &str) -> Result<OutputFormat> {
    match value {
        "text" => Ok(OutputFormat::Text),
        "json" => Ok(OutputFormat::Json),
        "stream-json" => Ok(OutputFormat::StreamJson),
        other => bail!(
            "The AGNES_OUTPUT_FORMAT value {other:?} is invalid; expected text, json, or stream-json."
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{FileConfig, OutputFormat, Overrides, PermissionMode, Settings, find, load};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agnes-config-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn resolve(
        overrides: &Overrides,
        file: &FileConfig,
        env: &[(&str, &str)],
    ) -> anyhow::Result<Settings> {
        let lookup = lookup(env);
        Settings::resolve(overrides, file, &lookup)
    }

    #[test]
    fn flags_override_environment_and_file() {
        let file = FileConfig {
            model: Some("file-model".to_owned()),
            max_output: Some(100),
            ..FileConfig::default()
        };
        let overrides = Overrides {
            model: Some("flag-model".to_owned()),
            max_output: Some(300),
            ..Overrides::default()
        };
        let settings = resolve(
            &overrides,
            &file,
            &[("AGNES_MODEL", "env-model"), ("AGNES_MAX_OUTPUT", "200")],
        )
        .unwrap();
        assert_eq!(settings.model.as_deref(), Some("flag-model"));
        assert_eq!(settings.max_output, 300);
    }

    #[test]
    fn environment_overrides_the_file() {
        let file = FileConfig {
            provider: Some("mock".to_owned()),
            max_iterations: Some(2),
            ..FileConfig::default()
        };
        let settings = resolve(
            &Overrides::default(),
            &file,
            &[
                ("AGNES_PROVIDER", "anthropic"),
                ("AGNES_MAX_ITERATIONS", "7"),
            ],
        )
        .unwrap();
        assert_eq!(settings.provider.as_deref(), Some("anthropic"));
        assert_eq!(settings.max_iterations, Some(7));
    }

    #[test]
    fn defaults_are_used_without_any_source() {
        let settings = resolve(&Overrides::default(), &FileConfig::default(), &[]).unwrap();
        assert_eq!(settings.permission_mode, PermissionMode::WorkspaceWrite);
        assert_eq!(settings.output_format, OutputFormat::Text);
        assert_eq!(settings.max_output, super::DEFAULT_MAX_OUTPUT);
        assert_eq!(settings.max_output, 32_000);
        assert_eq!(settings.max_iterations, None);
        assert_eq!(settings.context_window, super::DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn rejects_an_invalid_environment_number() {
        let error = resolve(
            &Overrides::default(),
            &FileConfig::default(),
            &[("AGNES_MAX_OUTPUT", "many")],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The AGNES_MAX_OUTPUT value \"many\" is invalid."
        );
        assert!(error.source().is_some());
    }

    #[test]
    fn parses_permission_and_format_from_the_file() {
        let file: FileConfig =
            toml::from_str("permission_mode = \"read-only\"\noutput_format = \"stream-json\"\n")
                .unwrap();
        assert_eq!(file.permission_mode, Some(PermissionMode::ReadOnly));
        assert_eq!(file.output_format, Some(OutputFormat::StreamJson));
    }

    #[test]
    fn rejects_unknown_file_keys() {
        let error = toml::from_str::<FileConfig>("modle = \"typo\"\n").unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn parses_skill_and_directory_lists() {
        let file: FileConfig =
            toml::from_str("skills = [\"./skills\"]\nadd_dirs = [\"./vendor\"]\n").unwrap();
        assert_eq!(file.skills, [PathBuf::from("./skills")]);
        assert_eq!(file.add_dirs, [PathBuf::from("./vendor")]);
    }

    #[test]
    fn finds_a_config_in_an_ancestor() {
        let root = temp_root("find");
        std::fs::create_dir_all(root.join(".agnes")).unwrap();
        std::fs::write(root.join(".agnes/config.toml"), "max_output = 10\n").unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();

        let found = find(&root.join("src/nested")).unwrap();

        assert_eq!(found, root.join(".agnes/config.toml"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_explicit_config_is_reported() {
        let root = temp_root("missing");
        let path = root.join("nope.toml");
        let error = load(Some(&path), &root, &lookup(&[])).unwrap_err();
        assert!(error.to_string().contains("Could not read config"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loads_an_explicit_config() {
        let root = temp_root("explicit");
        let path = root.join("config.toml");
        std::fs::write(&path, "max_output = 42\n").unwrap();

        let (config, loaded) = load(Some(Path::new(&path)), &root, &lookup(&[])).unwrap();

        assert_eq!(config.max_output, Some(42));
        assert_eq!(loaded, Some(path));
        std::fs::remove_dir_all(root).unwrap();
    }
}
