//! Running handwritten workflows, from the CLI or through the main agent.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use agnes_agent::{
    Agent, AgentFactory, BuildError, KernelAgentFactory, Layer, RequestContext, SubagentConfig,
    Text, Tool, ToolError, ToolPreview, TurnCall, TurnError, TurnService, TurnStream,
    TurnStreamEvent,
};
use agnes_provider::Provider;
use agnes_workflow::{
    RunLog, RunMetadata, RunStats, RunStatus, WorkflowContext, WorkflowError, WorkflowLimits,
    WorkflowRegistry,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::observer::MainObserver;

/// Runs registered workflows against one provider and one subagent factory.
#[derive(Clone)]
pub(crate) struct WorkflowRunner {
    registry: WorkflowRegistry,
    provider: Arc<dyn Provider>,
    agents: Arc<dyn AgentFactory>,
    limits: WorkflowLimits,
    run_root: PathBuf,
}

impl fmt::Debug for WorkflowRunner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkflowRunner")
            .field("registry", &self.registry)
            .field("limits", &self.limits)
            .field("run_root", &self.run_root)
            .finish_non_exhaustive()
    }
}

impl WorkflowRunner {
    pub(crate) fn new(
        registry: WorkflowRegistry,
        provider: Arc<dyn Provider>,
        agents: Arc<dyn AgentFactory>,
        limits: WorkflowLimits,
        run_root: PathBuf,
    ) -> Self {
        Self {
            registry,
            provider,
            agents,
            limits,
            run_root,
        }
    }

    /// Returns a copy that writes run logs under `run_root`.
    #[must_use]
    pub(crate) fn with_run_root(mut self, run_root: PathBuf) -> Self {
        self.run_root = run_root;
        self
    }

    pub(crate) fn registry(&self) -> &WorkflowRegistry {
        &self.registry
    }

    /// Describes every workflow as a JSON object, including its argument
    /// schema.
    pub(crate) fn list_json(&self) -> Vec<Value> {
        self.registry
            .iter()
            .map(|workflow| {
                let meta = workflow.meta();
                json!({
                    "name": meta.name,
                    "version": meta.version,
                    "description": meta.description,
                    "phases": meta.phases,
                    "args_schema": workflow.args_schema(),
                })
            })
            .collect()
    }

    /// Runs one workflow, recording `run.json` and `events.jsonl` under the
    /// configured root.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowRunError::Unknown`] when no workflow has that name,
    /// [`WorkflowRunError::Workflow`] when the workflow fails, and
    /// [`WorkflowRunError::Log`] when the run log cannot be written.
    pub(crate) async fn run(
        &self,
        name: &str,
        args: Value,
    ) -> Result<WorkflowOutcome, WorkflowRunError> {
        let workflow = self
            .registry
            .get_shared(name)
            .ok_or_else(|| WorkflowRunError::Unknown(name.to_owned()))?;
        let log = Arc::new(
            RunLog::create(
                &self.run_root,
                RunMetadata::new(name, args.clone()).with_model(self.provider.model().as_str()),
            )
            .map_err(WorkflowRunError::Log)?,
        );
        let context = WorkflowContext::with_factory(
            Arc::new(Arc::clone(&self.provider)),
            Arc::clone(&self.agents),
            self.limits.clone(),
        );
        context.attach_run_log(Arc::clone(&log));

        let result = workflow.run_erased(context.clone(), args).await;
        let stats = context.stats();
        match result {
            Ok(output) => {
                log.finish(RunStatus::Completed, stats, None)
                    .map_err(WorkflowRunError::Log)?;
                Ok(WorkflowOutcome {
                    output,
                    stats,
                    run_id: log.id().to_owned(),
                    log_dir: log.dir().to_path_buf(),
                })
            }
            Err(error) => {
                let message = error.to_string();
                let run_status = if matches!(error, WorkflowError::Cancelled) {
                    RunStatus::Cancelled
                } else {
                    RunStatus::Failed
                };
                log.finish(run_status, stats, Some(&message))
                    .map_err(WorkflowRunError::Log)?;
                Err(WorkflowRunError::Workflow(error))
            }
        }
    }
}

/// Forwards subagent turn events to the CLI renderer.
#[derive(Debug, Clone)]
pub(crate) struct TapLayer {
    observer: Arc<MainObserver>,
}

impl TapLayer {
    fn new(observer: Arc<MainObserver>) -> Self {
        Self { observer }
    }
}

impl<S> Layer<S> for TapLayer
where
    S: TurnService + 'static,
{
    type Service = TapService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TapService {
            inner,
            observer: Arc::clone(&self.observer),
        }
    }
}

pub(crate) struct TapService<S> {
    inner: S,
    observer: Arc<MainObserver>,
}

impl<S> TurnService for TapService<S>
where
    S: TurnService,
{
    async fn run_turn<'a>(&'a self, call: TurnCall<'a>) -> Result<TurnStream<'a>, TurnError> {
        let stream = self.inner.run_turn(call).await?;
        let observer = Arc::clone(&self.observer);
        let tapped = stream.map(move |item| {
            if let Ok(TurnStreamEvent::Event(event)) = &item {
                observer.event(event.clone());
            }
            item
        });
        Ok(Box::pin(tapped) as TurnStream<'a>)
    }
}

/// Builds workflow subagents, optionally tapping their streams to the main
/// renderer.
pub(crate) struct CliAgentFactory {
    base: KernelAgentFactory,
    observer: Option<Arc<MainObserver>>,
}

impl CliAgentFactory {
    pub(crate) fn new(base: KernelAgentFactory, observer: Option<Arc<MainObserver>>) -> Self {
        Self { base, observer }
    }
}

impl AgentFactory for CliAgentFactory {
    fn build(&self, config: SubagentConfig) -> Result<Agent, BuildError> {
        let provider = Arc::clone(config.provider());
        let base = config.apply(self.base.config())?;
        match &self.observer {
            Some(observer) => Ok(Agent::builder(provider, base)
                .layer(TapLayer::new(Arc::clone(observer)))
                .build()),
            None => Ok(Agent::builder(provider, base).build()),
        }
    }
}

/// What a completed workflow run returned.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WorkflowOutcome {
    /// The workflow's JSON output.
    pub(crate) output: Value,
    /// Counters accumulated by the run.
    pub(crate) stats: RunStats,
    /// Directory holding `run.json` and `events.jsonl`.
    pub(crate) log_dir: PathBuf,
    /// Identifier of this run, also the log directory name.
    pub(crate) run_id: String,
}

/// Failures when running a workflow by name.
#[derive(Debug, Error)]
pub(crate) enum WorkflowRunError {
    /// No registered workflow has that name.
    #[error("unknown workflow `{0}`; run `agnes workflow list` to see the registered names")]
    Unknown(String),
    /// The workflow returned an error.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// The run log could not be written.
    #[error("could not write the run log: {0}")]
    Log(#[from] std::io::Error),
}

/// The main agent's `Workflow` tool.
///
/// It is only registered when `--workflows` is set. The tool itself requires
/// approval, so a single approval happens before the workflow starts; the
/// workflow's subagents then inherit this session's tools and approver.
#[derive(Debug)]
pub(crate) struct WorkflowTool {
    runner: Arc<WorkflowRunner>,
}

impl WorkflowTool {
    pub(crate) fn new(runner: Arc<WorkflowRunner>) -> Self {
        Self { runner }
    }
}

#[derive(Debug, Deserialize)]
struct Input {
    name: String,
    #[serde(default)]
    args: Value,
}

#[async_trait]
impl Tool for WorkflowTool {
    fn name(&self) -> &'static str {
        "Workflow"
    }

    fn description(&self) -> &'static str {
        "Run a handwritten workflow by name. Its subagents use this session's tools and permissions."
    }

    fn input_schema(&self) -> Value {
        let names: Vec<&str> = self
            .runner
            .registry()
            .iter()
            .map(|workflow| workflow.meta().name)
            .collect();
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Workflow to run",
                    "enum": names
                },
                "args": {
                    "type": "object",
                    "description": "Arguments for the workflow, matching its argument schema"
                }
            },
            "required": ["name"]
        })
    }

    async fn preview(&self, _context: &RequestContext, input: &Value) -> Option<ToolPreview> {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<missing name>");
        let args = input.get("args").cloned().unwrap_or(Value::Null);
        let rendered = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
        Some(ToolPreview::text(format!(
            "workflow: {name}\nargs:\n{rendered}"
        )))
    }

    async fn call(&self, _context: &RequestContext, input: Value) -> Result<Text, ToolError> {
        let Input { name, args } =
            serde_json::from_value(input).map_err(|error| ToolError::InvalidInput {
                message: Text::from(error.to_string()),
            })?;
        let args = if args.is_null() { json!({}) } else { args };
        let outcome = self
            .runner
            .run(&name, args)
            .await
            .map_err(|error| match error {
                WorkflowRunError::Unknown(message) => ToolError::InvalidInput {
                    message: Text::from(message),
                },
                WorkflowRunError::Workflow(WorkflowError::InvalidArgs { source }) => {
                    ToolError::InvalidInput {
                        message: Text::from(source.to_string()),
                    }
                }
                other => ToolError::CommandFailed {
                    message: Text::from(other.to_string()),
                },
            })?;
        let rendered = json!({
            "output": outcome.output,
            "stats": outcome.stats,
            "run_id": outcome.run_id,
            "log": outcome.log_dir,
        });
        let rendered =
            serde_json::to_string_pretty(&rendered).map_err(|error| ToolError::CommandFailed {
                message: Text::from(error.to_string()),
            })?;
        Ok(Text::from(rendered))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agnes_agent::{AgentConfig, KernelAgentFactory, ToolError};
    use agnes_provider::MockProvider;
    use agnes_workflow::{WorkflowLimits, WorkflowRegistry};
    use serde_json::{Value, json};

    use super::*;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_root() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agnes-cli-workflows-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn tool(root: PathBuf) -> WorkflowTool {
        let mut registry = WorkflowRegistry::new();
        agnes_workflow_preset::register_all(&mut registry)
            .expect("the repository workflows are valid");
        let provider: Arc<dyn Provider> = Arc::new(MockProvider::new());
        let agents = Arc::new(KernelAgentFactory::new(
            AgentConfig::builder()
                .build()
                .expect("the test configuration is valid"),
        ));
        let runner =
            WorkflowRunner::new(registry, provider, agents, WorkflowLimits::default(), root);
        WorkflowTool::new(Arc::new(runner))
    }

    #[test]
    fn schema_enumerates_the_workflow_names() {
        let root = temp_root();
        let schema = tool(root.clone()).input_schema();
        assert_eq!(
            schema["properties"]["name"]["enum"],
            json!(["review-files"])
        );
        assert_eq!(schema["required"], json!(["name"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn runs_a_workflow_and_reports_the_log() {
        let root = temp_root();
        let output = tool(root.clone())
            .call(
                &RequestContext::new(),
                json!({"name": "review-files", "args": {"files": ["src/lib.rs"]}}),
            )
            .await
            .expect("the mock provider answers");
        let decoded: Value = serde_json::from_str(output.as_str()).unwrap();
        assert_eq!(decoded["output"]["reviews"][0]["file"], "src/lib.rs");
        assert_eq!(decoded["stats"]["agents_completed"], 2);
        let log = PathBuf::from(decoded["log"].as_str().unwrap());
        assert!(log.join("run.json").is_file());
        assert!(log.join("events.jsonl").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unknown_workflows_are_invalid_input() {
        let root = temp_root();
        let error = tool(root.clone())
            .call(&RequestContext::new(), json!({"name": "missing"}))
            .await
            .expect_err("no workflow has that name");
        assert!(matches!(error, ToolError::InvalidInput { .. }));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn arguments_that_do_not_match_the_workflow_are_invalid_input() {
        let root = temp_root();
        let error = tool(root.clone())
            .call(
                &RequestContext::new(),
                json!({"name": "review-files", "args": {}}),
            )
            .await
            .expect_err("`files` is required");
        assert!(matches!(error, ToolError::InvalidInput { .. }));
        std::fs::remove_dir_all(root).unwrap();
    }
}
