//! Shared turn-boundary scanning for the default history policies.
//!
//! Both [`RawHistoryPolicy`](crate::RawHistoryPolicy) and
//! [`SummaryHistoryPolicy`](crate::SummaryHistoryPolicy) replay the same
//! committed-turn rules: only finished turns count, an aborted or abandoned
//! turn is dropped, and an open tail belongs to the current turn only when its
//! `TurnStarted` matches `current_turn`. This module owns that mechanism;
//! policies keep their own projection and checkpoint semantics on top of it.

use agnes_history::{DownstreamEvent, Event, EventReaderHandle, Seq};
use agnes_provider::Usage;
use futures_util::StreamExt;

use crate::policy::{ContextError, ProjectedEntry, ProjectedSource, Projection};

/// A downstream fact recorded inside a finished turn.
pub(crate) struct CommittedDownstream {
    pub(crate) seq: Seq,
    pub(crate) event: DownstreamEvent,
}

/// The result of scanning the log up to `through`.
pub(crate) struct LogScan {
    /// Entries from finished turns plus the open tail when it is the current
    /// turn.
    pub(crate) entries: Vec<ProjectedEntry>,
    /// Downstream facts from finished turns only; incomplete tails never
    /// contribute checkpoints to a restore.
    pub(crate) downstream: Vec<CommittedDownstream>,
    /// Last sequence observed inside the requested range.
    pub(crate) last_seq: Seq,
}

impl LogScan {
    /// The sequence this scan proves was processed.
    pub(crate) fn materialized_through(&self, through: Option<Seq>) -> Seq {
        through.map_or(self.last_seq, |limit| limit.min(self.last_seq))
    }
}

struct OpenTurn {
    start: Seq,
    entries: Vec<ProjectedEntry>,
    downstream: Vec<CommittedDownstream>,
}

/// Scans the log from the start through `through` (or the latest event).
pub(crate) async fn scan_log(
    reader: &EventReaderHandle,
    through: Option<Seq>,
    current_turn: Seq,
) -> Result<LogScan, ContextError> {
    let mut stream = reader.stream_from(Seq::ZERO).await?;
    let mut committed = Vec::new();
    let mut downstream = Vec::new();
    let mut open: Option<OpenTurn> = None;
    let mut last_seq = Seq::ZERO;

    while let Some(stored) = stream.next().await {
        let stored = stored?;
        if through.is_some_and(|limit| stored.seq > limit) {
            break;
        }
        last_seq = stored.seq;
        match stored.event {
            Event::TurnStarted => {
                // A new turn without a terminator means the previous one was
                // abandoned; drop it.
                open = Some(OpenTurn {
                    start: stored.seq,
                    entries: Vec::new(),
                    downstream: Vec::new(),
                });
            }
            Event::UserMessage(message)
            | Event::AssistantMessage(message)
            | Event::ToolResult(message) => {
                let entry = ProjectedEntry {
                    source: ProjectedSource::Event(stored.seq),
                    message,
                };
                match &mut open {
                    Some(turn) => turn.entries.push(entry),
                    None => committed.push(entry),
                }
            }
            Event::TurnFinished { turn_start } => {
                if let Some(turn) = open.take()
                    && turn.start == turn_start
                {
                    committed.extend(turn.entries);
                    downstream.extend(turn.downstream);
                }
            }
            Event::TurnAborted { turn_start, .. } => {
                if open.as_ref().is_some_and(|turn| turn.start == turn_start) {
                    open = None;
                }
            }
            Event::Downstream(event) => {
                if let Some(turn) = &mut open {
                    turn.downstream.push(CommittedDownstream {
                        seq: stored.seq,
                        event,
                    });
                }
            }
        }
    }

    if let Some(turn) = open
        && turn.start == current_turn
    {
        committed.extend(turn.entries);
    }

    Ok(LogScan {
        entries: committed,
        downstream,
        last_seq,
    })
}

/// Builds a raw projection with no replacements or downstream facts.
pub(crate) fn raw_projection(
    entries: Vec<ProjectedEntry>,
    materialized_through: Seq,
) -> Projection {
    Projection {
        entries,
        superseded: Vec::new(),
        appended: Vec::new(),
        summarized_through: None,
        materialized_through,
        usage: Usage::default(),
    }
}
