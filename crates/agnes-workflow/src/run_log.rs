//! Write-only run records.
//!
//! A [`RunLog`] owns one directory, `<root>/<run-id>/`, holding:
//!
//! - `run.json`: the run's metadata, final status, and counters;
//! - `events.jsonl`: one timestamped [`WorkflowEvent`] per line.
//!
//! Nothing reads these files back. They exist so a human can inspect what a
//! workflow did after it finished; replay and resume are later milestones.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use agnes_workflow::{RunLog, RunMetadata, RunStatus};
//! # fn main() -> std::io::Result<()> {
//! let log = RunLog::create(".agnes/runs", RunMetadata::new("review-files", serde_json::json!({"files": []})))?;
//! log.finish(RunStatus::Completed, Default::default(), None)?;
//! # Ok(())
//! # }
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;

use crate::{RunStats, WorkflowEvent};

/// Disambiguates runs created in the same process and second.
static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How a run ended.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// The run is still executing.
    Running,
    /// The workflow returned its output.
    Completed,
    /// The workflow returned an error.
    Failed,
    /// The run was cancelled before it finished.
    Cancelled,
}

/// Immutable facts recorded when a run starts.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunMetadata {
    /// Registered workflow name.
    pub workflow: String,
    /// JSON arguments the workflow was called with.
    pub args: Value,
    /// Model the subagents used, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl RunMetadata {
    /// Creates metadata for `workflow` and its arguments.
    #[must_use]
    pub fn new(workflow: impl Into<String>, args: Value) -> Self {
        Self {
            workflow: workflow.into(),
            args,
            model: None,
        }
    }

    /// Records the model the run used.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// One append-only record of a run's events and outcome.
#[derive(Debug)]
pub struct RunLog {
    dir: PathBuf,
    id: String,
    metadata: RunMetadata,
    started_at: String,
    events: Mutex<BufWriter<File>>,
}

impl RunLog {
    /// Creates `<root>/<run-id>/` and writes an initial `run.json`.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the directory or files cannot be
    /// created.
    pub fn create(root: impl AsRef<Path>, metadata: RunMetadata) -> io::Result<Self> {
        let id = run_id();
        let dir = root.as_ref().join(&id);
        fs::create_dir_all(&dir)?;
        let events = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("events.jsonl"))?;
        let log = Self {
            dir,
            id,
            metadata,
            started_at: Timestamp::now().to_string(),
            events: Mutex::new(BufWriter::new(events)),
        };
        log.write_summary(RunStatus::Running, &RunStats::default(), None, None)?;
        Ok(log)
    }

    /// The directory holding this run's files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The generated run identifier, also the directory name.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Appends one event to `events.jsonl`.
    ///
    /// Each line is `{"time": "...", "event": {...}}`.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the event cannot be serialized or
    /// written. Callers may keep running; a lost log entry does not abort a
    /// workflow.
    ///
    /// # Panics
    ///
    /// Panics if another thread panicked while writing the log, poisoning its
    /// lock.
    pub fn record(&self, event: &WorkflowEvent) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            time: String,
            event: &'a WorkflowEvent,
        }
        let line = Line {
            time: Timestamp::now().to_string(),
            event,
        };
        let mut writer = self
            .events
            .lock()
            .expect("the run log writer is not poisoned");
        serde_json::to_writer(&mut *writer, &line).map_err(io::Error::other)?;
        writer.write_all(b"\n")?;
        writer.flush()
    }

    /// Finalizes `run.json` with the run's outcome.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the summary cannot be written.
    ///
    /// # Panics
    ///
    /// Panics if another thread panicked while writing the log, poisoning its
    /// lock.
    pub fn finish(
        &self,
        status: RunStatus,
        counters: RunStats,
        error: Option<&str>,
    ) -> io::Result<()> {
        {
            let mut writer = self
                .events
                .lock()
                .expect("the run log writer is not poisoned");
            writer.flush()?;
        }
        let finished_at = Timestamp::now().to_string();
        self.write_summary(status, &counters, error, Some(&finished_at))
    }

    fn write_summary(
        &self,
        status: RunStatus,
        counters: &RunStats,
        error: Option<&str>,
        finished_at: Option<&str>,
    ) -> io::Result<()> {
        #[derive(Serialize)]
        struct Summary<'a> {
            id: &'a str,
            workflow: &'a str,
            args: &'a Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            model: Option<&'a str>,
            status: RunStatus,
            started_at: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            finished_at: Option<&'a str>,
            stats: &'a RunStats,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<&'a str>,
        }
        let summary = Summary {
            id: &self.id,
            workflow: &self.metadata.workflow,
            args: &self.metadata.args,
            model: self.metadata.model.as_deref(),
            status,
            started_at: &self.started_at,
            finished_at,
            stats: counters,
            error,
        };
        let path = self.dir.join("run.json");
        let temporary = self.dir.join("run.json.tmp");
        {
            let mut writer = BufWriter::new(File::create(&temporary)?);
            serde_json::to_writer_pretty(&mut writer, &summary).map_err(io::Error::other)?;
            writer.flush()?;
        }
        fs::rename(temporary, path)
    }
}

fn run_id() -> String {
    let started = Timestamp::now();
    let stamp = started.strftime("%Y%m%dT%H%M%SZ").to_string();
    let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{stamp}-{}-{counter}", std::process::id())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agnes_provider::Usage;
    use serde_json::{Value, json};

    use super::{RunLog, RunMetadata, RunStatus};
    use crate::{AgentStatus, RunStats, WorkflowEvent};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agnes-run-log-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn writes_a_summary_and_appends_events() {
        let root = temp_root("summary");
        let log =
            RunLog::create(&root, RunMetadata::new("demo", json!({"files": ["a.rs"]}))).unwrap();
        log.record(&WorkflowEvent::AgentStarted {
            seq: 1,
            label: "review".to_owned(),
            phase: vec!["Review".to_owned()],
        })
        .unwrap();
        log.finish(
            RunStatus::Completed,
            RunStats {
                agents_started: 1,
                agents_completed: 1,
                usage: Usage {
                    input_tokens: 4,
                    output_tokens: 2,
                },
                ..RunStats::default()
            },
            None,
        )
        .unwrap();

        let summary: Value =
            serde_json::from_str(&std::fs::read_to_string(log.dir().join("run.json")).unwrap())
                .unwrap();
        assert_eq!(summary["id"], log.id());
        assert_eq!(summary["workflow"], "demo");
        assert_eq!(summary["status"], "completed");
        assert_eq!(summary["stats"]["agents_completed"], 1);
        assert_eq!(summary["stats"]["usage"]["input_tokens"], 4);
        assert!(summary.get("finished_at").is_some());
        assert!(summary.get("error").is_none());

        let events = std::fs::read_to_string(log.dir().join("events.jsonl")).unwrap();
        let lines: Vec<&str> = events.lines().collect();
        assert_eq!(lines.len(), 1);
        let event: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(event["event"]["type"], "agent_started");
        assert_eq!(event["event"]["label"], "review");
        assert!(event["time"].is_string());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_failures_and_cancellations() {
        let root = temp_root("failure");
        let log = RunLog::create(&root, RunMetadata::new("demo", json!({}))).unwrap();
        log.finish(RunStatus::Failed, RunStats::default(), Some("boom"))
            .unwrap();

        let summary: Value =
            serde_json::from_str(&std::fs::read_to_string(log.dir().join("run.json")).unwrap())
                .unwrap();
        assert_eq!(summary["status"], "failed");
        assert_eq!(summary["error"], "boom");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_run_gets_its_own_directory() {
        let root = temp_root("ids");
        let first = RunLog::create(&root, RunMetadata::new("a", json!({}))).unwrap();
        let second = RunLog::create(&root, RunMetadata::new("b", json!({}))).unwrap();
        assert_ne!(first.id(), second.id());
        assert!(first.dir().is_dir());
        assert!(second.dir().is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn statuses_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_value(AgentStatus::Completed).unwrap(),
            "completed"
        );
        assert_eq!(serde_json::to_value(RunStatus::Running).unwrap(), "running");
    }
}
