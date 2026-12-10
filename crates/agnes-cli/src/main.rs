mod provider;

use std::ffi::OsString;
use std::path::PathBuf;

use agnes_agent::{AgentBuilder, History, Prompt};
use agnes_skill::SkillSet;
use agnes_tool as tools;
use clap::Parser;
use provider::ProviderConfig;

/// Command-line options for the Agnes agent.
#[derive(Debug, Parser)]
#[command(name = "agnes", version, about = "Run one Agnes agent turn.")]
struct Cli {
    /// Load skills from a directory; may be repeated.
    ///
    /// Overrides `AGNES_SKILLS_DIRS` when at least one flag is given.
    #[arg(long, value_name = "DIR")]
    skills: Vec<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let skills = resolve_skills(cli.skills)?;

    let provider = ProviderConfig::from_env()?.build()?;
    let workspace = tools::Workspace::new(std::env::current_dir()?)?;
    let mut agent = AgentBuilder::new(provider)
        .with_tools([tools::Read::new(workspace)])
        .with_skills(skills)
        .with_history(History::default())
        .max_output(2000)
        .with_system_prompt(Prompt::try_from("你是一个智能助手")?)
        .build()?;

    let result = agent.run_turn(Prompt::try_from("你好")?).await?;
    println!("{result}");
    Ok(())
}

/// Resolves skill directories from flags, then `AGNES_SKILLS_DIRS`.
fn resolve_skills(flags: Vec<PathBuf>) -> anyhow::Result<SkillSet> {
    resolve_skills_with(flags, |key| std::env::var_os(key))
}

fn resolve_skills_with(
    flags: Vec<PathBuf>,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<SkillSet> {
    let directories = if flags.is_empty() {
        lookup("AGNES_SKILLS_DIRS").map_or_else(Vec::new, |raw| {
            std::env::split_paths(&raw).collect::<Vec<PathBuf>>()
        })
    } else {
        flags
    };
    if directories.is_empty() {
        Ok(SkillSet::default())
    } else {
        Ok(SkillSet::discover_all(&directories)?)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agnes_skill::SkillSet;
    use clap::Parser;
    use clap::error::ErrorKind;

    use super::{Cli, resolve_skills_with};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_skill_root(name: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("agnes-cli-{}-{id}", std::process::id()));
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\ndescription: {name} skill.\n---\nBody."),
        )
        .unwrap();
        root
    }

    fn names(skills: &SkillSet) -> Vec<&str> {
        skills.iter().map(|skill| skill.name().as_str()).collect()
    }

    #[test]
    fn parses_repeated_skill_directories() {
        let cli = Cli::try_parse_from([
            "agnes",
            "--skills",
            "/skills/one",
            "--skills",
            "/skills/two",
        ])
        .unwrap();
        assert_eq!(
            cli.skills,
            vec![PathBuf::from("/skills/one"), PathBuf::from("/skills/two")]
        );
    }

    #[test]
    fn parses_no_skills() {
        let cli = Cli::try_parse_from(["agnes"]).unwrap();
        assert_eq!(cli.skills.len(), 0);
    }

    #[test]
    fn rejects_unknown_arguments() {
        let error = Cli::try_parse_from(["agnes", "--nope"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }

    #[test]
    fn renders_help() {
        let error = Cli::try_parse_from(["agnes", "--help"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayHelp);
    }

    #[test]
    fn falls_back_to_the_environment() {
        let env_root = temp_skill_root("from-env");
        let skills =
            resolve_skills_with(Vec::new(), |_| Some(OsString::from(env_root.clone()))).unwrap();
        assert_eq!(names(&skills), ["from-env"]);
        std::fs::remove_dir_all(&env_root).unwrap();
    }

    #[test]
    fn flags_override_the_environment() {
        let flag_root = temp_skill_root("from-flag");
        let env_root = temp_skill_root("from-env");
        let skills = resolve_skills_with(vec![flag_root.clone()], |_| {
            Some(OsString::from(env_root.clone()))
        })
        .unwrap();
        assert_eq!(names(&skills), ["from-flag"]);
        std::fs::remove_dir_all(&flag_root).unwrap();
        std::fs::remove_dir_all(&env_root).unwrap();
    }
}
