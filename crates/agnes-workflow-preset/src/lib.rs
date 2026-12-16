//! The repository's preset workflows.
//!
//! This crate is the explicit registration point for workflows that ship with
//! Agnes. [`register_all`] adds them to a [`WorkflowRegistry`]; the CLI and the
//! main agent's `Workflow` tool both call it. Adding a preset means writing an
//! `impl Workflow` here and registering it in [`register_all`].

use agnes_workflow::{
    AgentOpts, Prompt, Workflow, WorkflowContext, WorkflowError, WorkflowMeta, WorkflowRegistry,
};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Arguments for [`ReviewFiles`].
///
/// Deliberately small: a workflow describes work for subagents, it never reads
/// files itself.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReviewFilesArgs {
    /// Paths to review. Must not be empty.
    pub files: Vec<String>,
    /// What the reviewers should look for. Defaults to correctness and missing
    /// error handling.
    #[serde(default)]
    pub focus: Option<String>,
}

/// The result of [`ReviewFiles`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewFilesOutput {
    /// One review per requested file, in input order.
    pub reviews: Vec<FileReview>,
    /// A summary across all reviews.
    pub summary: String,
}

/// One file's review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileReview {
    /// The reviewed path.
    pub file: String,
    /// The reviewer's findings.
    pub review: String,
}

/// Reviews a set of files in parallel, then summarizes the findings.
///
/// Each file gets its own subagent, so the reviewers cannot see each other's
/// work; a final subagent merges the results. The workflow never touches the
/// filesystem itself: subagents do that with their own tools.
#[derive(Debug)]
pub struct ReviewFiles;

#[async_trait]
impl Workflow for ReviewFiles {
    type Args = ReviewFilesArgs;
    type Output = ReviewFilesOutput;

    const META: WorkflowMeta = WorkflowMeta {
        name: "review-files",
        description: "Review each file with a subagent, then summarize the findings",
        version: 1,
        phases: &["Review", "Summarize"],
    };

    async fn run(
        &self,
        ctx: WorkflowContext,
        args: ReviewFilesArgs,
    ) -> Result<ReviewFilesOutput, WorkflowError> {
        if args.files.is_empty() {
            return Err(WorkflowError::failed(
                "`files` must contain at least one path",
            ));
        }
        let focus = args
            .focus
            .clone()
            .unwrap_or_else(|| "correctness and missing error handling".to_owned());
        let review_phase = ctx.phase("Review");
        let pipeline_focus = focus.clone();
        let results = review_phase
            .pipeline(args.files.clone(), 2, move |ctx, file| {
                let focus = pipeline_focus.clone();
                async move {
                    let prompt = Prompt::try_from(format!(
                        "Review the file `{file}` for {focus}. Read it first, then report \
                         concrete findings. If the file is fine, say so."
                    ))?;
                    ctx.agent(prompt, AgentOpts::new().with_label(file.clone()))
                        .await
                }
            })
            .await?;

        let mut reviews = Vec::with_capacity(results.len());
        for (file, result) in args.files.into_iter().zip(results) {
            match result {
                Ok(review) => reviews.push(FileReview { file, review }),
                Err(error) => {
                    return Err(WorkflowError::failed_with(
                        format!("review of `{file}` failed"),
                        error,
                    ));
                }
            }
        }

        let mut prompt = String::from("Summarize these file reviews into a short report.\n");
        for review in &reviews {
            prompt.push_str("\n## ");
            prompt.push_str(&review.file);
            prompt.push('\n');
            prompt.push_str(&review.review);
            prompt.push('\n');
        }
        let summary = ctx
            .phase("Summarize")
            .agent(
                Prompt::try_from(prompt)?,
                AgentOpts::new().with_label("summary"),
            )
            .await
            .map_err(|error| WorkflowError::failed_with("summary failed", error))?;

        Ok(ReviewFilesOutput { reviews, summary })
    }
}

/// Adds every repository workflow to `registry`.
///
/// # Errors
///
/// Returns [`WorkflowError`] when a workflow name is invalid or duplicated.
pub fn register_all(registry: &mut WorkflowRegistry) -> Result<(), WorkflowError> {
    registry.register(ReviewFiles)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agnes_provider::MockProvider;
    use agnes_workflow::{
        AgentConfig, Workflow, WorkflowContext, WorkflowLimits, WorkflowRegistry,
    };

    use super::{ReviewFiles, ReviewFilesArgs, register_all};

    fn context() -> WorkflowContext {
        WorkflowContext::new(
            Arc::new(MockProvider::new()),
            AgentConfig::builder()
                .build()
                .expect("the test spec is valid"),
            WorkflowLimits::default(),
        )
    }

    #[test]
    fn registers_the_repository_workflows() {
        let mut registry = WorkflowRegistry::new();
        register_all(&mut registry).expect("the workflows are valid");
        assert_eq!(registry.len(), 1);
        assert!(registry.get("review-files").is_some());
    }

    #[tokio::test]
    async fn reviews_each_file_then_summarizes() {
        let output = ReviewFiles
            .run(
                context(),
                ReviewFilesArgs {
                    files: vec!["src/lib.rs".to_owned(), "src/main.rs".to_owned()],
                    focus: Some("error handling".to_owned()),
                },
            )
            .await
            .expect("the mock provider answers every subagent");

        assert_eq!(output.reviews.len(), 2);
        assert_eq!(output.reviews[0].file, "src/lib.rs");
        assert!(output.reviews[0].review.contains("src/lib.rs"));
        assert!(output.summary.contains("src/lib.rs"));
    }

    #[tokio::test]
    async fn rejects_an_empty_file_list() {
        let error = ReviewFiles
            .run(
                context(),
                ReviewFilesArgs {
                    files: Vec::new(),
                    focus: None,
                },
            )
            .await
            .expect_err("an empty review is a usage error");
        assert_eq!(
            error.to_string(),
            "The workflow failed: `files` must contain at least one path."
        );
    }
}
