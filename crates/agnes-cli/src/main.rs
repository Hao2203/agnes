//! The Agnes command-line harness: a streaming REPL and one-shot runner.

mod approver;
mod config;
mod observer;
mod provider;

use std::io::{IsTerminal, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use agnes_agent::{
    Agent, AgentBuilder, AgentEvent, Prompt, SkillSet, Tool, TurnObserver, Workspace,
};
use agnes_provider::{Provider, ProviderBackend};
use agnes_tool::{Bash, Edit, Glob, Grep, Read, Write};
use anyhow::{Context, Result};
use clap::Parser;
use provider::ProviderConfig;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use approver::{CliApprover, Prompting};
use config::{OutputFormat, Overrides, PermissionMode, Settings};
use observer::CliObserver;

/// Command-line options for the Agnes agent.
#[derive(Debug, Parser)]
#[command(name = "agnes", version, about = "Run an Agnes agent.")]
struct Cli {
    /// Prompt to run once. Without it, reads stdin or starts a REPL.
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,

    /// Print the answer and exit instead of starting a REPL.
    #[arg(long)]
    print: bool,

    /// Output format: text, json, or stream-json [default: text].
    #[arg(long, value_enum)]
    output_format: Option<OutputFormat>,

    /// Permission mode: plan, read-only, workspace-write, or danger
    /// [default: workspace-write].
    #[arg(long, value_enum)]
    permission_mode: Option<PermissionMode>,

    /// Model id, overriding `AGNES_MODEL` and the project file.
    #[arg(long)]
    model: Option<String>,

    /// Provider backend: mock, anthropic, or openai.
    #[arg(long)]
    provider: Option<String>,

    /// Base system prompt.
    #[arg(long)]
    system: Option<String>,

    /// Per-response output token budget.
    #[arg(long)]
    max_output: Option<u32>,

    /// Model round trips allowed per turn.
    #[arg(long)]
    max_iterations: Option<usize>,

    /// Approve a tool without prompting; may be repeated.
    #[arg(long = "allow-tool", value_name = "NAME")]
    allow_tools: Vec<String>,

    /// Load skills from a directory; may be repeated.
    #[arg(long, value_name = "DIR")]
    skills: Vec<PathBuf>,

    /// Add a directory to the workspace; may be repeated.
    #[arg(long = "add-dir", value_name = "DIR")]
    add_dirs: Vec<PathBuf>,

    /// Project config file [default: .agnes/config.toml].
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Context-window estimate for the usage warning.
    #[arg(long)]
    context_window: Option<u32>,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv()?;
    let cli = Cli::parse();
    let cwd = std::env::current_dir().context("could not determine the working directory")?;
    let (file, _config_path) = config::load(cli.config.as_deref(), &cwd, &env_lookup)?;

    let overrides = Overrides {
        model: cli.model.clone(),
        provider: cli.provider.clone(),
        system: cli.system.clone(),
        max_output: cli.max_output,
        max_iterations: cli.max_iterations,
        permission_mode: cli.permission_mode,
        output_format: cli.output_format,
        skills: cli.skills.clone(),
        add_dirs: cli.add_dirs.clone(),
        context_window: cli.context_window,
    };
    let settings = Settings::resolve(&overrides, &file, &env_lookup)?;

    let provider = ProviderConfig::from_lookup(|key| settings.lookup(key))?.build()?;
    let model = provider.model().clone();
    let skills = load_skills(&settings.skills)?;
    let workspace =
        Workspace::with_roots(std::iter::once(cwd).chain(settings.add_dirs.iter().cloned()))
            .context("could not open the workspace")?;

    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(Read::new(workspace.clone())),
        Arc::new(Write::new(workspace.clone())),
        Arc::new(Edit::new(workspace.clone())),
        Arc::new(Glob::new(workspace.clone())),
        Arc::new(Grep::new(workspace.clone())),
        Arc::new(Bash::new(workspace)),
    ];

    let prompting = if !cli.print && std::io::stdin().is_terminal() {
        Prompting::Interactive
    } else {
        Prompting::Headless
    };
    let approver = CliApprover::new(settings.permission_mode, prompting, cli.allow_tools.clone());
    let observer = CliObserver::spawn(settings.output_format);
    observer.on_event(&AgentEvent::session_started(
        format!("local-{}", std::process::id()),
        model.as_str(),
    ));

    let mut builder = AgentBuilder::new(provider)
        .with_shared_tools(tools)
        .with_skills(skills)
        .with_observer(Arc::new(observer.clone()))
        .with_approver(Arc::new(approver))
        .max_output(settings.max_output)
        .with_max_iterations(settings.max_iterations);
    if let Some(system) = &settings.system {
        builder = builder.with_system_prompt(
            Prompt::try_from(system.as_str()).context("the system prompt is too long")?,
        );
    }
    let mut agent = builder.build().context("could not build the agent")?;

    let mut warned = false;
    match cli.prompt {
        Some(prompt) => {
            run_turn(&mut agent, &observer, &settings, prompt, &mut warned).await?;
        }
        None if cli.print || !std::io::stdin().is_terminal() => {
            let prompt = read_stdin().await?;
            run_turn(&mut agent, &observer, &settings, prompt, &mut warned).await?;
        }
        None => {
            repl(&mut agent, &observer, &settings, &mut warned).await?;
        }
    }
    observer.flush().await;
    Ok(())
}

async fn run_turn(
    agent: &mut Agent<ProviderBackend>,
    observer: &CliObserver,
    settings: &Settings,
    prompt: String,
    warned: &mut bool,
) -> Result<()> {
    observer.begin_turn();
    let prompt = Prompt::try_from(prompt).context("the prompt is too long")?;
    let result = match agent.run_turn(prompt).await {
        Ok(result) => result,
        Err(error) => {
            observer.flush().await;
            return Err(error.into());
        }
    };
    observer.flush().await;
    if settings.output_format == OutputFormat::Json {
        let encoded =
            serde_json::to_string(&result).context("could not serialize the turn result")?;
        println!("{encoded}");
    }
    warn_if_context_is_large(observer, settings, warned);
    Ok(())
}

async fn repl(
    agent: &mut Agent<ProviderBackend>,
    observer: &CliObserver,
    settings: &Settings,
    warned: &mut bool,
) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        eprint!("> ");
        std::io::stderr()
            .flush()
            .context("could not write the prompt")?;
        let Some(line) = lines.next_line().await.context("could not read stdin")? else {
            break;
        };
        let input = line.trim();
        match input {
            "" => {}
            "/exit" | "/quit" => break,
            "/help" => {
                observer.notice("commands: /exit, /quit, /help");
                observer.flush().await;
            }
            _ => {
                if let Err(error) =
                    run_turn(agent, observer, settings, input.to_owned(), warned).await
                {
                    observer.notice(format!("error: {error:#}"));
                    observer.flush().await;
                }
            }
        }
    }
    Ok(())
}

async fn read_stdin() -> Result<String> {
    let mut input = String::new();
    tokio::io::stdin()
        .read_to_string(&mut input)
        .await
        .context("could not read stdin")?;
    let input = input.trim_end_matches(['\n', '\r']).to_owned();
    if input.trim().is_empty() {
        anyhow::bail!("no prompt provided on stdin");
    }
    Ok(input)
}

fn load_skills(directories: &[PathBuf]) -> Result<SkillSet> {
    if directories.is_empty() {
        return Ok(SkillSet::default());
    }
    SkillSet::discover_all(directories).context("could not load skills")
}

fn warn_if_context_is_large(observer: &CliObserver, settings: &Settings, warned: &mut bool) {
    if *warned || settings.context_window == 0 {
        return;
    }
    let used = u64::from(observer.input_tokens());
    let limit = u64::from(settings.context_window);
    if used.saturating_mul(100) >= limit.saturating_mul(80) {
        let percent = used.saturating_mul(100) / limit;
        observer.notice(format!(
            "warning: the conversation uses about {used} of {limit} context tokens ({percent}%)"
        ));
        *warned = true;
    }
}

fn env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;

    use super::Cli;
    use crate::config::{OutputFormat, PermissionMode};

    #[test]
    fn parses_a_prompt_and_flags() {
        let cli = Cli::try_parse_from([
            "agnes",
            "explain this repo",
            "--print",
            "--output-format",
            "stream-json",
            "--permission-mode",
            "plan",
        ])
        .unwrap();

        assert_eq!(cli.prompt.as_deref(), Some("explain this repo"));
        assert!(cli.print);
        assert_eq!(cli.output_format, Some(OutputFormat::StreamJson));
        assert_eq!(cli.permission_mode, Some(PermissionMode::Plan));
    }

    #[test]
    fn collects_repeated_directories() {
        let cli = Cli::try_parse_from([
            "agnes",
            "--skills",
            "/skills/one",
            "--skills",
            "/skills/two",
            "--add-dir",
            "/vendor",
        ])
        .unwrap();

        assert_eq!(
            cli.skills,
            vec![PathBuf::from("/skills/one"), PathBuf::from("/skills/two")]
        );
        assert_eq!(cli.add_dirs, vec![PathBuf::from("/vendor")]);
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(Cli::try_parse_from(["agnes", "--nope"]).is_err());
    }
}
