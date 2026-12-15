//! The Agnes command-line harness: a streaming REPL and one-shot runner.

mod config;
mod keys;
mod observer;
mod policy;
mod provider;
mod tui;
mod workflows;

use std::io::{IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agnes_agent::{
    Agent, AgentConfig, AgentEvent, ApprovalPolicy, Cancellation, KernelAgentFactory, Prompt,
    RequestContext, SkillSet, Tool, TurnCall, TurnError, TurnResult, TurnSession, TurnStream,
    TurnStreamEvent, Usage, Workspace,
};
use agnes_provider::Provider;
use agnes_tool::{Bash, Edit, Glob, Grep, Read, Write};
use agnes_workflow::{WorkflowLimits, WorkflowRegistry};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use provider::ProviderConfig;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use config::{OutputFormat, Overrides, PermissionMode, Settings};
use keys::{Interrupt, StdinGate, TerminalMode, TurnKey, TurnKeyReader};
use observer::{CliObserver, MainObserver};
use policy::{CliApprovalPolicy, Prompter, Prompting, StdinPrompter};
use tui::{UiObserver, UiPrompter};
use workflows::{CliAgentFactory, WorkflowRunner, WorkflowTool};

/// Command-line options for the Agnes agent.
#[derive(Debug, Parser)]
#[command(name = "agnes", version, about = "Run an Agnes agent.")]
struct Cli {
    /// Subcommand to run instead of a prompt.
    #[command(subcommand)]
    command: Option<Command>,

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

    /// Per-response output token budget [default: 32000].
    #[arg(long)]
    max_output: Option<u32>,

    /// Model round trips allowed per turn [default: no limit].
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

    /// Enable the Workflow tool so the main agent can run workflows.
    #[arg(long)]
    workflows: bool,

    /// Directory for workflow run logs [default: .agnes/runs].
    #[arg(long, value_name = "DIR")]
    run_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect and run handwritten workflows.
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
}

#[derive(Debug, Subcommand)]
enum WorkflowCommand {
    /// List the registered workflows.
    List {
        /// Print one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run a registered workflow.
    Run {
        /// Workflow name.
        name: String,
        /// Arguments as a JSON object [default: {}].
        #[arg(long, value_name = "JSON")]
        args: Option<String>,
        /// Read arguments from a JSON file.
        #[arg(long, value_name = "FILE", conflicts_with = "args")]
        args_file: Option<PathBuf>,
        /// Directory for this run's log.
        #[arg(long, value_name = "DIR")]
        run_dir: Option<PathBuf>,
        /// Print the outcome as one JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[expect(
    clippy::too_many_lines,
    reason = "the composition root reads as one wiring sequence"
)]
#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv()?;
    let cli = Cli::parse();
    let cwd = std::env::current_dir().context("could not determine the working directory")?;
    let settings = resolve_settings(&cli, &cwd)?;

    let provider: Arc<dyn Provider> =
        Arc::new(ProviderConfig::from_lookup(|key| settings.lookup(key))?.build()?);
    let model = provider.model().clone();
    let skills = load_skills(&settings.skills)?;
    let workspace = Workspace::with_roots(
        std::iter::once(cwd.clone()).chain(settings.add_dirs.iter().cloned()),
    )
    .context("could not open the workspace")?;
    let base_tools = toolset(workspace);

    let prompting = if !cli.print && std::io::stdin().is_terminal() {
        Prompting::Interactive
    } else {
        Prompting::Headless
    };
    let stdin = Arc::new(StdinGate::new());
    // The full-screen UI replaces the line REPL for an interactive text
    // session; one-shot, JSON, and subcommand runs keep the streaming path.
    let use_tui = cli.command.is_none()
        && cli.prompt.is_none()
        && prompting == Prompting::Interactive
        && settings.output_format == OutputFormat::Text;
    let channels = use_tui.then(tui::channels);
    let (observer, prompter): (MainObserver, Arc<dyn Prompter>) = match &channels {
        Some((channels, _, _)) => (
            MainObserver::Ui(UiObserver::new(channels.events.clone())),
            Arc::new(UiPrompter::new(channels.events.clone())),
        ),
        None => (
            MainObserver::Cli(CliObserver::spawn(settings.output_format)),
            Arc::new(StdinPrompter::new(Arc::clone(&stdin))),
        ),
    };
    let policy: Arc<dyn ApprovalPolicy> = Arc::new(CliApprovalPolicy::new(
        settings.permission_mode,
        prompting,
        cli.allow_tools.clone(),
        prompter,
    ));
    let observer = Arc::new(observer);
    observer.event(AgentEvent::session_started(
        format!("local-{}", std::process::id()),
        model.as_str(),
    ));

    let mut registry = WorkflowRegistry::new();
    agnes_workflow_preset::register_all(&mut registry).context("could not register workflows")?;
    // Workflow subcommands print only their outcome; the main agent streams
    // subagent progress through the renderer.
    let subagent_config = build_config(
        &settings,
        base_tools.clone(),
        skills.clone(),
        Arc::clone(&policy),
    )?;
    let factory_observer = if cli.command.is_some() {
        None
    } else {
        Some(Arc::clone(&observer))
    };
    let factory = CliAgentFactory::new(KernelAgentFactory::new(subagent_config), factory_observer);
    let runner = Arc::new(WorkflowRunner::new(
        registry,
        Arc::clone(&provider),
        Arc::new(factory),
        WorkflowLimits::default(),
        settings.run_root(&cwd),
    ));

    if let Some(command) = cli.command {
        handle_command(command, &runner, &cwd).await?;
        observer.flush().await;
        return Ok(());
    }

    let mut main_tools = base_tools;
    if settings.workflows {
        main_tools.push(Arc::new(WorkflowTool::new(Arc::clone(&runner))) as Arc<dyn Tool>);
    }
    let main_config = build_config(&settings, main_tools, skills, policy)?;
    let agent = Agent::builder(Arc::clone(&provider), main_config).build();
    let mut session = TurnSession::in_memory();

    let mut warned = false;
    match cli.prompt {
        Some(prompt) => {
            let outcome = run_turn(
                &agent,
                &mut session,
                &observer,
                &settings,
                prompting,
                &stdin,
                prompt,
                &mut warned,
            )
            .await?;
            finish_once(outcome)?;
        }
        None if cli.print || !std::io::stdin().is_terminal() => {
            let prompt = read_stdin().await?;
            let outcome = run_turn(
                &agent,
                &mut session,
                &observer,
                &settings,
                prompting,
                &stdin,
                prompt,
                &mut warned,
            )
            .await?;
            finish_once(outcome)?;
        }
        None if use_tui => {
            let (channels, events, commands) =
                channels.expect("the terminal UI channels are created in terminal mode");
            tui::run(
                agent,
                session,
                model.as_str().to_owned(),
                channels,
                events,
                commands,
            )
            .await?;
        }
        None => {
            repl(
                &agent,
                &mut session,
                &observer,
                &settings,
                &stdin,
                &mut warned,
            )
            .await?;
            // Interrupting at the prompt leaves a blocking stdin read
            // pending, and dropping the runtime would wait for it forever.
            observer.flush().await;
            std::process::exit(0);
        }
    }
    observer.flush().await;
    Ok(())
}

fn resolve_settings(cli: &Cli, cwd: &Path) -> Result<Settings> {
    let (file, _config_path) = config::load(cli.config.as_deref(), cwd, &env_lookup)?;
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
        run_dir: cli.run_dir.clone(),
        workflows: cli.workflows,
    };
    Settings::resolve(&overrides, &file, &env_lookup)
}

fn toolset(workspace: Workspace) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(Read::new(workspace.clone())),
        Arc::new(Write::new(workspace.clone())),
        Arc::new(Edit::new(workspace.clone())),
        Arc::new(Glob::new(workspace.clone())),
        Arc::new(Grep::new(workspace.clone())),
        Arc::new(Bash::new(workspace)),
    ]
}

fn build_config(
    settings: &Settings,
    tools: Vec<Arc<dyn Tool>>,
    skills: SkillSet,
    policy: Arc<dyn ApprovalPolicy>,
) -> Result<AgentConfig> {
    let mut builder = AgentConfig::builder()
        .with_shared_tools(tools)
        .with_skills(skills)
        .with_approval_policy(policy)
        .max_output(settings.max_output);
    if let Some(max_iterations) = settings.max_iterations {
        builder = builder.with_max_iterations(max_iterations);
    }
    if let Some(system) = &settings.system {
        builder = builder.with_system_prompt(
            Prompt::try_from(system.as_str()).context("the system prompt is too long")?,
        );
    }
    builder
        .build()
        .context("could not build the agent configuration")
}

async fn handle_command(command: Command, runner: &Arc<WorkflowRunner>, cwd: &Path) -> Result<()> {
    match command {
        Command::Workflow { command } => match command {
            WorkflowCommand::List { json } => {
                if json {
                    list_workflows_json(runner)
                } else {
                    list_workflows(runner);
                    Ok(())
                }
            }
            WorkflowCommand::Run {
                name,
                args,
                args_file,
                run_dir,
                json,
            } => {
                let args = parse_workflow_args(args.as_deref(), args_file.as_deref())?;
                let runner = match run_dir {
                    Some(directory) => Arc::new(
                        runner
                            .as_ref()
                            .clone()
                            .with_run_root(absolute(cwd, &directory)),
                    ),
                    None => Arc::clone(runner),
                };
                let outcome = runner.run(&name, args).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&outcome.output)?);
                    eprintln!("run log: {}", outcome.log_dir.display());
                }
                Ok(())
            }
        },
    }
}

fn list_workflows_json(runner: &WorkflowRunner) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&runner.list_json())?);
    Ok(())
}

fn list_workflows(runner: &WorkflowRunner) {
    if runner.registry().is_empty() {
        println!("no workflows registered");
        return;
    }
    for workflow in runner.registry().iter() {
        let meta = workflow.meta();
        println!("{}\t{}\t{}", meta.name, meta.version, meta.description);
    }
}

fn parse_workflow_args(raw: Option<&str>, file: Option<&Path>) -> Result<Value> {
    if let Some(path) = file {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        return serde_json::from_str(&content)
            .with_context(|| format!("invalid JSON in {}", path.display()));
    }
    match raw {
        Some(text) => serde_json::from_str(text).context("could not parse --args as JSON"),
        None => Ok(serde_json::json!({})),
    }
}

fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// How one turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    /// The turn produced an answer.
    Completed,
    /// The user interrupted the turn, with Esc or Ctrl-C.
    Cancelled,
    /// The user pressed Ctrl-C twice.
    Exit,
}

/// REPL runs continue after a cancelled turn; one-shot runs exit with an error.
fn finish_once(outcome: RunOutcome) -> Result<()> {
    match outcome {
        RunOutcome::Completed => Ok(()),
        RunOutcome::Cancelled => anyhow::bail!("turn cancelled"),
        RunOutcome::Exit => anyhow::bail!("interrupted"),
    }
}

async fn drain_stream(stream: &mut TurnStream<'_>, observer: &MainObserver) {
    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnStreamEvent::Event(event)) => observer.event(event),
            Ok(TurnStreamEvent::Finished(_)) | Err(_) => break,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the turn runner forwards the CLI wiring directly"
)]
async fn run_turn(
    agent: &Agent,
    session: &mut TurnSession,
    observer: &MainObserver,
    settings: &Settings,
    prompting: Prompting,
    stdin: &Arc<StdinGate>,
    prompt: String,
    warned: &mut bool,
) -> Result<RunOutcome> {
    observer.begin_turn();
    let prompt = Prompt::try_from(prompt).context("the prompt is too long")?;
    let cancellation = Cancellation::new();
    let context = RequestContext::new().with_cancellation(cancellation.clone());
    let mut stream = agent
        .run_turn(TurnCall {
            session,
            context: &context,
            prompt,
            output_schema: None,
        })
        .await?;

    // On a terminal, Esc interrupts and a second Ctrl-C exits; the terminal
    // sends keys instead of signals while the mode guard is alive.
    let interactive = if prompting == Prompting::Interactive {
        TerminalMode::enable(stdin).context("could not switch the terminal to key input")?
    } else {
        None
    };
    let outcome: Result<TurnResult, TurnError> = if let Some(_mode) = interactive {
        let Some(mut keys) = TurnKeyReader::start(stdin) else {
            anyhow::bail!("could not start reading terminal keys");
        };
        loop {
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(TurnStreamEvent::Event(event))) => observer.event(event),
                    Some(Ok(TurnStreamEvent::Finished(result))) => break Ok(result),
                    Some(Err(error)) => break Err(error),
                    None => break Err(TurnError::Incomplete { usage: Usage::default() }),
                },
                key = keys.next() => match key {
                    TurnKey::Cancel => {
                        cancellation.cancel();
                        observer.notice("turn cancelled");
                        // Drive the turn to its rollback before returning
                        // to the prompt.
                        drain_stream(&mut stream, observer).await;
                        observer.flush().await;
                        return Ok(RunOutcome::Cancelled);
                    }
                    TurnKey::ArmExit => {
                        observer.notice("press Ctrl-C again to exit");
                        observer.flush().await;
                    }
                    TurnKey::Exit => {
                        cancellation.cancel();
                        drain_stream(&mut stream, observer).await;
                        observer.flush().await;
                        return Ok(RunOutcome::Exit);
                    }
                }
            }
        }
    } else {
        loop {
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(TurnStreamEvent::Event(event))) => observer.event(event),
                    Some(Ok(TurnStreamEvent::Finished(result))) => break Ok(result),
                    Some(Err(error)) => break Err(error),
                    None => break Err(TurnError::Incomplete { usage: Usage::default() }),
                },
                signal = tokio::signal::ctrl_c() => {
                    signal.context("could not listen for Ctrl-C")?;
                    cancellation.cancel();
                    observer.notice("turn cancelled");
                    // Drive the turn to its rollback before returning to the prompt.
                    drain_stream(&mut stream, observer).await;
                    observer.flush().await;
                    return Ok(RunOutcome::Cancelled);
                }
            }
        }
    };
    match outcome {
        Ok(result) => {
            let encoded = if settings.output_format == OutputFormat::Json {
                Some(
                    serde_json::to_string(&result)
                        .context("could not serialize the turn result")?,
                )
            } else {
                None
            };
            observer.finished(result);
            observer.flush().await;
            if let Some(encoded) = encoded {
                println!("{encoded}");
            }
            warn_if_context_is_large(observer, settings, warned);
            Ok(RunOutcome::Completed)
        }
        Err(error) => {
            observer.failed(&error);
            observer.flush().await;
            Err(error.into())
        }
    }
}

async fn repl(
    agent: &Agent,
    session: &mut TurnSession,
    observer: &MainObserver,
    settings: &Settings,
    stdin: &Arc<StdinGate>,
    warned: &mut bool,
) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut interrupt = Interrupt::listen().context("could not listen for Ctrl-C")?;
    let mut exit_armed = false;
    loop {
        eprint!("> ");
        std::io::stderr()
            .flush()
            .context("could not write the prompt")?;
        let line = tokio::select! {
            line = lines.next_line() => {
                exit_armed = false;
                line.context("could not read stdin")?
            }
            () = interrupt.next() => {
                if exit_armed {
                    observer.notice("exiting");
                    observer.flush().await;
                    break;
                }
                exit_armed = true;
                observer.notice("press Ctrl-C again to exit");
                observer.flush().await;
                continue;
            }
        };
        let Some(line) = line else {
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
            _ => match run_turn(
                agent,
                session,
                observer,
                settings,
                Prompting::Interactive,
                stdin,
                input.to_owned(),
                warned,
            )
            .await
            {
                // `run_turn` already reported a cancellation.
                Ok(RunOutcome::Cancelled | RunOutcome::Completed) => {}
                Ok(RunOutcome::Exit) => {
                    observer.flush().await;
                    break;
                }
                Err(error) => {
                    observer.notice(format!("error: {error:#}"));
                    observer.flush().await;
                }
            },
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

fn warn_if_context_is_large(observer: &MainObserver, settings: &Settings, warned: &mut bool) {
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

    use super::{Cli, Command, WorkflowCommand};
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
        assert!(cli.command.is_none());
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

    #[test]
    fn parses_workflow_list() {
        let cli = Cli::try_parse_from(["agnes", "workflow", "list", "--json"]).unwrap();
        match cli.command {
            Some(Command::Workflow {
                command: WorkflowCommand::List { json },
            }) => assert!(json),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_workflow_run_with_arguments() {
        let cli = Cli::try_parse_from([
            "agnes",
            "--workflows",
            "workflow",
            "run",
            "review-files",
            "--args",
            r#"{"files":["src/lib.rs"]}"#,
        ])
        .unwrap();
        assert!(cli.workflows);
        match cli.command {
            Some(Command::Workflow {
                command:
                    WorkflowCommand::Run {
                        name,
                        args,
                        args_file,
                        run_dir,
                        json,
                    },
            }) => {
                assert_eq!(name, "review-files");
                assert_eq!(args.as_deref(), Some(r#"{"files":["src/lib.rs"]}"#));
                assert!(args_file.is_none());
                assert!(run_dir.is_none());
                assert!(!json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rejects_args_and_args_file_together() {
        assert!(
            Cli::try_parse_from([
                "agnes",
                "workflow",
                "run",
                "review-files",
                "--args",
                "{}",
                "--args-file",
                "args.json",
            ])
            .is_err()
        );
    }
}
