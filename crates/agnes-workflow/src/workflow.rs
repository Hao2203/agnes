//! Handwritten workflows: the author-facing trait and the registry that
//! exposes them to hosts.
//!
//! A workflow is an ordinary Rust type implementing [`Workflow`]. It declares
//! its identity in [`Workflow::META`] and its argument type, which is turned
//! into a JSON Schema by `schemars` so hosts and models can discover the
//! shape. [`WorkflowRegistry`] stores workflows behind [`ErasedWorkflow`] so
//! the CLI and the `Workflow` tool can run them by name.
//!
//! ```no_run
//! use agnes_workflow::{Workflow, WorkflowContext, WorkflowError, WorkflowMeta};
//! use async_trait::async_trait;
//! use schemars::JsonSchema;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Debug, Deserialize, JsonSchema)]
//! struct Args {
//!     subject: String,
//! }
//!
//! #[derive(Debug, Serialize)]
//! struct Output {
//!     summary: String,
//! }
//!
//! struct Summarize;
//!
//! #[async_trait]
//! impl Workflow for Summarize {
//!     type Args = Args;
//!     type Output = Output;
//!
//!     const META: WorkflowMeta = WorkflowMeta {
//!         name: "summarize",
//!         description: "Summarize a subject",
//!         version: 1,
//!         phases: &["Summarize"],
//!     };
//!
//!     async fn run(&self, ctx: WorkflowContext, args: Args) -> Result<Output, WorkflowError> {
//!         let summary = ctx
//!             .agent(
//!                 agnes_workflow::Prompt::try_from(format!("Summarize {}", args.subject))?,
//!                 agnes_workflow::AgentOpts::new(),
//!             )
//!             .await
//!             .map_err(|error| WorkflowError::failed(error.to_string()))?;
//!         Ok(Output { summary })
//!     }
//! }
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{NameProblem, WorkflowContext, WorkflowError};

/// Static identity and documentation for a workflow.
///
/// Author workflows declare one as their [`Workflow::META`] associated
/// constant, so the value must be usable in a `const` context: all fields are
/// public and the type can be built with a struct literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkflowMeta {
    /// Registry key and CLI name. Must be non-empty and contain no whitespace.
    pub name: &'static str,
    /// One-line description shown by `agnes workflow list`.
    pub description: &'static str,
    /// Author-managed version number.
    pub version: u32,
    /// Human-readable phase names, outermost first.
    pub phases: &'static [&'static str],
}

/// A handwritten workflow.
///
/// Implement this trait directly; there is no attribute macro in v1. The
/// workflow's [`WorkflowContext`] can only reach tools through subagents, so a
/// workflow describes the work, it does not perform file or shell operations
/// itself.
#[async_trait]
pub trait Workflow: Send + Sync + 'static {
    /// The JSON-decoded argument object.
    type Args: DeserializeOwned + JsonSchema + Send;

    /// The value returned to the caller.
    type Output: Serialize + Send;

    /// Identity and documentation.
    const META: WorkflowMeta;

    /// Runs the workflow.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowError`] when the workflow cannot complete. Use
    /// [`WorkflowError::failed`] for a workflow-specific failure.
    async fn run(
        &self,
        ctx: WorkflowContext,
        args: Self::Args,
    ) -> Result<Self::Output, WorkflowError>;
}

/// A workflow that accepts JSON arguments and returns JSON output.
///
/// This is the object-safe view stored in [`WorkflowRegistry`] and held by the
/// CLI and the `Workflow` tool.
#[async_trait]
pub trait ErasedWorkflow: Send + Sync {
    /// Identity and documentation.
    fn meta(&self) -> &'static WorkflowMeta;

    /// JSON Schema describing the argument object.
    fn args_schema(&self) -> Value;

    /// Decodes `args`, runs the workflow, and encodes its output.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowError::InvalidArgs`] when `args` does not match the
    /// argument type, [`WorkflowError::Serialization`] when the output cannot
    /// be encoded, or the error the workflow itself returns.
    async fn run_erased(&self, ctx: WorkflowContext, args: Value) -> Result<Value, WorkflowError>;
}

#[async_trait]
impl<W: Workflow> ErasedWorkflow for W {
    fn meta(&self) -> &'static WorkflowMeta {
        &W::META
    }

    fn args_schema(&self) -> Value {
        schemars::schema_for!(W::Args).to_value()
    }

    async fn run_erased(&self, ctx: WorkflowContext, args: Value) -> Result<Value, WorkflowError> {
        let args: W::Args =
            serde_json::from_value(args).map_err(|source| WorkflowError::InvalidArgs {
                message: agnes_agent::Text::from(source.to_string()),
                source,
            })?;
        let output = W::run(self, ctx, args).await?;
        serde_json::to_value(output).map_err(|source| WorkflowError::Serialization {
            message: agnes_agent::Text::from(source.to_string()),
            source,
        })
    }
}

/// A named collection of workflows.
///
/// Registration order does not matter: [`WorkflowRegistry::iter`] yields
/// workflows sorted by `META.name`.
#[derive(Clone, Default)]
pub struct WorkflowRegistry {
    workflows: BTreeMap<&'static str, Arc<dyn ErasedWorkflow>>,
}

impl WorkflowRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `workflow`, rejecting an invalid or duplicate name.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowError::InvalidWorkflowName`] when the name is empty
    /// or contains whitespace, and [`WorkflowError::DuplicateWorkflow`] when
    /// another workflow already uses it.
    pub fn register<W: Workflow>(&mut self, workflow: W) -> Result<(), WorkflowError> {
        let meta = &W::META;
        validate_name(meta.name)?;
        if self.workflows.contains_key(meta.name) {
            return Err(WorkflowError::DuplicateWorkflow {
                name: meta.name.to_owned(),
            });
        }
        self.workflows
            .insert(meta.name, Arc::new(workflow) as Arc<dyn ErasedWorkflow>);
        Ok(())
    }

    /// Looks up a workflow by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&dyn ErasedWorkflow> {
        self.workflows.get(name).map(Arc::as_ref)
    }

    /// Looks up a workflow and clones the shared handle.
    #[must_use]
    pub fn get_shared(&self, name: &str) -> Option<Arc<dyn ErasedWorkflow>> {
        self.workflows.get(name).map(Arc::clone)
    }

    /// Workflows in name order.
    pub fn iter(&self) -> impl Iterator<Item = &dyn ErasedWorkflow> {
        self.workflows.values().map(Arc::as_ref)
    }

    /// The number of registered workflows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.workflows.len()
    }

    /// Returns `true` when no workflow is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.workflows.is_empty()
    }
}

fn validate_name(name: &str) -> Result<(), WorkflowError> {
    let reason = if name.is_empty() {
        Some(NameProblem::Empty)
    } else if name.chars().any(char::is_whitespace) {
        Some(NameProblem::ContainsWhitespace)
    } else {
        None
    };
    match reason {
        Some(reason) => Err(WorkflowError::InvalidWorkflowName {
            name: name.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

impl fmt::Debug for WorkflowRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&&'static str> = self.workflows.keys().collect();
        formatter
            .debug_struct("WorkflowRegistry")
            .field("workflows", &names)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::{Workflow, WorkflowMeta, WorkflowRegistry};
    use crate::{WorkflowContext, WorkflowError, WorkflowLimits};

    #[derive(Debug, Deserialize, JsonSchema)]
    struct EchoArgs {
        value: String,
    }

    #[derive(Debug, Serialize)]
    struct EchoOutput {
        value: String,
    }

    struct Echo;

    #[async_trait]
    impl Workflow for Echo {
        type Args = EchoArgs;
        type Output = EchoOutput;

        const META: WorkflowMeta = WorkflowMeta {
            name: "echo",
            description: "Echo a value",
            version: 1,
            phases: &["Echo"],
        };

        async fn run(
            &self,
            _ctx: WorkflowContext,
            args: EchoArgs,
        ) -> Result<EchoOutput, WorkflowError> {
            Ok(EchoOutput { value: args.value })
        }
    }

    struct OtherEcho;

    #[async_trait]
    impl Workflow for OtherEcho {
        type Args = EchoArgs;
        type Output = EchoOutput;

        const META: WorkflowMeta = WorkflowMeta {
            name: "echo",
            description: "Also echoes",
            version: 2,
            phases: &[],
        };

        async fn run(
            &self,
            _ctx: WorkflowContext,
            args: EchoArgs,
        ) -> Result<EchoOutput, WorkflowError> {
            Ok(EchoOutput { value: args.value })
        }
    }

    struct BlankName;

    #[async_trait]
    impl Workflow for BlankName {
        type Args = EchoArgs;
        type Output = EchoOutput;

        const META: WorkflowMeta = WorkflowMeta {
            name: "",
            description: "invalid",
            version: 1,
            phases: &[],
        };

        async fn run(
            &self,
            _ctx: WorkflowContext,
            _args: EchoArgs,
        ) -> Result<EchoOutput, WorkflowError> {
            Err(WorkflowError::failed("unused"))
        }
    }

    fn context() -> WorkflowContext {
        WorkflowContext::new(
            std::sync::Arc::new(agnes_provider::MockProvider::new()),
            agnes_agent::AgentSpec::builder().build().unwrap(),
            WorkflowLimits::default(),
        )
    }

    #[test]
    fn registers_and_looks_up_workflows() {
        let mut registry = WorkflowRegistry::new();
        registry.register(Echo).unwrap();
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.get("echo").unwrap().meta().version, 1);
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn rejects_duplicate_and_invalid_names() {
        let mut registry = WorkflowRegistry::new();
        registry.register(Echo).unwrap();
        assert!(matches!(
            registry.register(OtherEcho),
            Err(WorkflowError::DuplicateWorkflow { name }) if name == "echo"
        ));
        assert!(matches!(
            registry.register(BlankName),
            Err(WorkflowError::InvalidWorkflowName { .. })
        ));
    }

    #[test]
    fn exposes_the_argument_schema() {
        let mut registry = WorkflowRegistry::new();
        registry.register(Echo).unwrap();
        let schema = registry.get("echo").unwrap().args_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["value"]["type"], "string");
        assert_eq!(schema["required"], json!(["value"]));
    }

    #[tokio::test]
    async fn decodes_arguments_and_encodes_output() {
        let mut registry = WorkflowRegistry::new();
        registry.register(Echo).unwrap();
        let workflow = registry.get_shared("echo").unwrap();

        let output = workflow
            .run_erased(context(), json!({"value": "hi"}))
            .await
            .unwrap();
        assert_eq!(output, json!({"value": "hi"}));
    }

    #[tokio::test]
    async fn rejects_arguments_that_do_not_match() {
        let mut registry = WorkflowRegistry::new();
        registry.register(Echo).unwrap();
        let workflow = registry.get_shared("echo").unwrap();

        let error = workflow
            .run_erased(context(), json!({}))
            .await
            .expect_err("the required field is missing");
        assert!(matches!(error, WorkflowError::InvalidArgs { .. }));
    }
}
