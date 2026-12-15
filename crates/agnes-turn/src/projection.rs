//! Applying a policy's projection to a session read model.

use std::collections::HashSet;

use agnes_history::{
    EntrySource, Event, EventReaderHandle, EventWriterHandle, History, HistoryEntry, Seq,
};
use agnes_message::{ContentBlock, Message, Role, Text, ToolId};
use agnes_provider::Usage;
use futures_util::StreamExt;

use crate::policy::{
    ContextError, HistoryPolicyHandle, MaterializeOutcome, MaterializeRequest, PolicyCapabilities,
    ProjectedEntry, ProjectedSource, Projection, SeqRange,
};

/// The effect of one materialization.
pub(crate) struct Materialized {
    /// Usage spent by the policy (for example, a summary call).
    pub usage: Usage,
    /// Event ranges the policy replaced.
    pub superseded: Vec<SeqRange>,
    /// Last sequence covered by a summary.
    pub summarized_through: Option<Seq>,
    /// Number of downstream events appended.
    pub appended: usize,
}

/// The new read model and receipt produced by applying a projection.
pub(crate) struct AppliedProjection {
    pub history: History,
    pub receipt: Materialized,
}

/// Runs the policy, validates its projection, appends downstream facts, and
/// builds the replacement read model.
///
/// Validation happens before any write. If appending a downstream fact fails,
/// facts already appended remain in the log while the read model is left
/// unchanged and the store error is returned.
pub(crate) async fn apply(
    policy: &HistoryPolicyHandle,
    history: &History,
    reader: &EventReaderHandle,
    writer: &EventWriterHandle,
    request: MaterializeRequest<'_>,
    capabilities: PolicyCapabilities<'_>,
) -> Result<Option<AppliedProjection>, ContextError> {
    let projection = match policy
        .materialize(history, reader, request, capabilities)
        .await?
    {
        MaterializeOutcome::Unchanged => return Ok(None),
        MaterializeOutcome::Projection(projection) => projection,
    };
    let latest = reader.latest_seq().await.map_err(ContextError::from)?;
    let turn_start = request.turn_start;
    let logged = read_current_turn(reader, turn_start, latest).await?;
    let current = CurrentTurn {
        turn_start,
        messages: &logged.messages,
        prompt_seq: logged.prompt_seq,
        rewrite: if policy.rewrites_current_turn() {
            CurrentTurnRewrite::Allowed
        } else {
            CurrentTurnRewrite::Forbidden
        },
    };
    validate_projection(
        &projection,
        latest,
        Some(&current),
        ProjectionMode::Materialize,
    )?;

    // Validation passed: the appended facts are safe to write. Their
    // sequence numbers are assigned here and resolved into the entries.
    let mut appended_seqs = Vec::with_capacity(projection.appended.len());
    for event in projection.appended {
        let seq = writer
            .append(Event::Downstream(event))
            .await
            .map_err(ContextError::from)?;
        appended_seqs.push(seq);
    }
    let entries = projection
        .entries
        .into_iter()
        .map(|entry| HistoryEntry {
            source: match entry.source {
                ProjectedSource::Event(seq) => EntrySource::Event(seq),
                ProjectedSource::Downstream(seq) => EntrySource::Downstream(seq),
                ProjectedSource::Appended(index) => EntrySource::Downstream(appended_seqs[index]),
            },
            message: entry.message,
        })
        .collect::<Vec<_>>();
    let mut through = projection.materialized_through;
    if let (Some(first), Some(last)) = (appended_seqs.first(), appended_seqs.last()) {
        if first.get() == through.get() + 1 {
            through = *last;
        }
    }
    let mut new_history = History::from_entries(entries, Some(through));
    new_history.set_summarized_through(projection.summarized_through);
    Ok(Some(AppliedProjection {
        history: new_history,
        receipt: Materialized {
            usage: projection.usage,
            superseded: projection.superseded,
            summarized_through: projection.summarized_through,
            appended: appended_seqs.len(),
        },
    }))
}

struct LoggedCurrentTurn {
    messages: Vec<(Seq, Message)>,
    prompt_seq: Option<Seq>,
}

async fn read_current_turn(
    reader: &EventReaderHandle,
    turn_start: Seq,
    latest: Seq,
) -> Result<LoggedCurrentTurn, ContextError> {
    let mut stream = reader
        .stream_from(turn_start)
        .await
        .map_err(ContextError::from)?;
    let mut messages = Vec::new();
    let mut prompt_seq = None;
    while let Some(item) = stream.next().await {
        let stored = item.map_err(ContextError::from)?;
        if stored.seq > latest {
            break;
        }
        match stored.event {
            Event::UserMessage(message) => {
                if prompt_seq.is_none() && stored.seq > turn_start {
                    prompt_seq = Some(stored.seq);
                }
                if stored.seq > turn_start {
                    messages.push((stored.seq, message));
                }
            }
            Event::AssistantMessage(message) | Event::ToolResult(message)
                if stored.seq > turn_start =>
            {
                messages.push((stored.seq, message));
            }
            _ => {}
        }
    }
    Ok(LoggedCurrentTurn {
        messages,
        prompt_seq,
    })
}

/// Validates a restore projection and turns it into a read model.
pub(crate) fn restore_history(
    projection: Projection,
    latest: Seq,
) -> Result<History, ContextError> {
    validate_projection(&projection, latest, None, ProjectionMode::Restore)?;
    let materialized_through = projection.materialized_through;
    let summarized_through = projection.summarized_through;
    let entries = projection
        .entries
        .into_iter()
        .map(|entry| {
            let source = match entry.source {
                ProjectedSource::Event(seq) => EntrySource::Event(seq),
                ProjectedSource::Downstream(seq) => EntrySource::Downstream(seq),
                ProjectedSource::Appended(_) => {
                    return Err(invalid(
                        "restore projections may not reference appended events",
                    ));
                }
            };
            Ok(HistoryEntry {
                source,
                message: entry.message,
            })
        })
        .collect::<Result<Vec<_>, ContextError>>()?;
    let mut history = History::from_entries(entries, Some(materialized_through));
    history.set_summarized_through(summarized_through);
    Ok(history)
}

/// Whether a policy may rewrite or drop non-prompt entries of the current
/// turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurrentTurnRewrite {
    Forbidden,
    Allowed,
}

/// The current turn's events from the log, used to check the prompt and
/// current-turn retention rules.
pub(crate) struct CurrentTurn<'a> {
    pub turn_start: Seq,
    pub messages: &'a [(Seq, Message)],
    pub prompt_seq: Option<Seq>,
    pub rewrite: CurrentTurnRewrite,
}

/// Whether a projection may append downstream facts and report usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectionMode {
    /// Restoring from the log: read-only, no appended facts.
    Restore,
    /// Materializing during a turn: may append checkpoint facts.
    Materialize,
}

impl ProjectionMode {
    const fn may_append(self) -> bool {
        matches!(self, Self::Materialize)
    }
}

/// Validates a projection against the kernel's rules 1–6 and 8.
pub(crate) fn validate_projection(
    projection: &Projection,
    latest_seq: Seq,
    current: Option<&CurrentTurn<'_>>,
    mode: ProjectionMode,
) -> Result<(), ContextError> {
    let appended_allowed = mode.may_append();

    // Rule 8: restore must not write. Materialization may append downstream
    // facts and report the usage spent to produce them.
    if !appended_allowed && !projection.appended.is_empty() {
        return Err(invalid(
            "restore projections may not append downstream events",
        ));
    }
    if !appended_allowed && projection.usage != Usage::default() {
        return Err(invalid("restore projections must not report usage"));
    }
    if projection.materialized_through > latest_seq {
        return Err(invalid(format!(
            "projection is ahead of the event log: through {} exceeds latest {}",
            projection.materialized_through.get(),
            latest_seq.get()
        )));
    }
    if latest_seq == Seq::ZERO && projection.materialized_through != Seq::ZERO {
        return Err(invalid("an empty log materializes through ZERO"));
    }
    validate_superseded(projection, latest_seq)?;
    validate_entries(projection, mode)?;

    if let Some(current) = current {
        validate_current_turn(projection, current)?;
    }

    validate_tool_pairing(&projection.entries)?;
    if matches!(mode, ProjectionMode::Materialize) {
        validate_request_shape(&projection.entries)?;
    }
    Ok(())
}

/// Rule 3: the supersession ledger is ordered, disjoint, and within bounds.
fn validate_superseded(projection: &Projection, latest_seq: Seq) -> Result<(), ContextError> {
    let mut previous_end: Option<Seq> = None;
    for range in &projection.superseded {
        if range.start > range.end {
            return Err(invalid(format!(
                "superseded range {}..={} starts after it ends",
                range.start.get(),
                range.end.get()
            )));
        }
        if range.end > latest_seq {
            return Err(invalid(format!(
                "superseded range {}..={} is beyond the event log (latest {})",
                range.start.get(),
                range.end.get(),
                latest_seq.get()
            )));
        }
        if previous_end.is_some_and(|end| range.start <= end) {
            return Err(invalid(format!(
                "superseded range {}..={} overlaps or is out of order",
                range.start.get(),
                range.end.get()
            )));
        }
        previous_end = Some(range.end);
    }
    Ok(())
}

fn is_superseded(projection: &Projection, seq: Seq) -> bool {
    projection
        .superseded
        .iter()
        .any(|range| range.start <= seq && seq <= range.end)
}

/// Rules 1–2: unique sources, ordered event entries, no superseded
/// survivors. A downstream checkpoint may expand into several ordered
/// entries, while core events and appended indexes remain unique.
fn validate_entries(projection: &Projection, mode: ProjectionMode) -> Result<(), ContextError> {
    let appended_allowed = mode.may_append();
    let mut seen_events = HashSet::new();
    let mut seen_downstream = HashSet::new();
    let mut seen_appended = HashSet::new();
    let mut last_event = Seq::ZERO;
    for entry in &projection.entries {
        match entry.source {
            ProjectedSource::Event(seq) => {
                if seq > projection.materialized_through {
                    return Err(invalid(watermark_message(seq, projection)));
                }
                if !seen_events.insert(seq) || seen_downstream.contains(&seq) {
                    return Err(invalid(duplicate_source_message(seq)));
                }
                if seq <= last_event {
                    return Err(invalid(format!(
                        "event entry {} is not after event {}",
                        seq.get(),
                        last_event.get()
                    )));
                }
                last_event = seq;
                if is_superseded(projection, seq) {
                    return Err(invalid(format!(
                        "retained event entry {} falls in a superseded range",
                        seq.get()
                    )));
                }
            }
            ProjectedSource::Downstream(seq) => {
                if seq > projection.materialized_through {
                    return Err(invalid(watermark_message(seq, projection)));
                }
                if seen_events.contains(&seq) {
                    return Err(invalid(duplicate_source_message(seq)));
                }
                if is_superseded(projection, seq) {
                    return Err(invalid(format!(
                        "retained downstream entry {} falls in a superseded range",
                        seq.get()
                    )));
                }
                seen_downstream.insert(seq);
            }
            ProjectedSource::Appended(index) => {
                if !appended_allowed {
                    return Err(invalid(
                        "restore projections may not reference appended events",
                    ));
                }
                if index >= projection.appended.len() {
                    return Err(invalid(format!(
                        "appended entry index {index} is out of range ({} appended events)",
                        projection.appended.len()
                    )));
                }
                if !seen_appended.insert(index) {
                    return Err(invalid(format!("duplicate appended entry index {index}")));
                }
            }
        }
    }
    Ok(())
}

/// Rules 4–5: the current prompt is retained verbatim, retained entries
/// match the log, and dropped current-turn entries are covered by
/// `superseded` when the policy opted into rewriting the current turn.
fn validate_current_turn(
    projection: &Projection,
    current: &CurrentTurn<'_>,
) -> Result<(), ContextError> {
    if let Some(prompt_seq) = current.prompt_seq {
        let expected = current
            .messages
            .iter()
            .find_map(|(seq, message)| (*seq == prompt_seq).then_some(message));
        let retained = projection
            .entries
            .iter()
            .find(|entry| entry.source == ProjectedSource::Event(prompt_seq));
        match (expected, retained) {
            (Some(expected), Some(entry)) if entry.message == *expected => {}
            _ => {
                return Err(invalid(format!(
                    "the current prompt (event {}) was dropped or rewritten",
                    prompt_seq.get()
                )));
            }
        }
    }
    for entry in &projection.entries {
        if let ProjectedSource::Event(seq) = entry.source {
            if seq > current.turn_start
                && !current
                    .messages
                    .iter()
                    .any(|(known, message)| *known == seq && *message == entry.message)
            {
                return Err(invalid(format!(
                    "current-turn entry {seq} does not match the log",
                    seq = seq.get()
                )));
            }
        }
    }
    for (seq, _) in current.messages {
        let retained = projection
            .entries
            .iter()
            .any(|entry| entry.source == ProjectedSource::Event(*seq));
        if retained {
            continue;
        }
        match current.rewrite {
            CurrentTurnRewrite::Forbidden => {
                return Err(invalid(format!(
                    "current-turn entry {} was dropped",
                    seq.get()
                )));
            }
            CurrentTurnRewrite::Allowed => {
                if !is_superseded(projection, *seq) {
                    return Err(invalid(format!(
                        "dropped current-turn entry {} is not covered by superseded",
                        seq.get()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Rule 7: a projection used for the next provider request must be a valid
/// request shape. Restores are not requests and skip this check.
fn validate_request_shape(entries: &[ProjectedEntry]) -> Result<(), ContextError> {
    let Some(first) = entries.first() else {
        return Err(invalid("a materialized context is empty"));
    };
    if first.message.role != Role::User {
        return Err(invalid(
            "a materialized context must start with a user message",
        ));
    }
    if entries
        .last()
        .is_some_and(|last| last.message.role != Role::User)
    {
        return Err(invalid(
            "a materialized context must end with a user message",
        ));
    }
    Ok(())
}

fn validate_tool_pairing(entries: &[ProjectedEntry]) -> Result<(), ContextError> {
    let mut index = 0;
    while index < entries.len() {
        let message = &entries[index].message;
        let uses = tool_uses(message);
        if !tool_results(message).is_empty() && uses.is_empty() {
            return Err(invalid("orphan tool result in the projection"));
        }
        if uses.is_empty() {
            index += 1;
            continue;
        }
        let Some(next) = entries.get(index + 1) else {
            return Err(invalid("a tool use has no matching result"));
        };
        if !tool_uses(&next.message).is_empty() || tool_results(&next.message) != uses {
            return Err(invalid("tool use and result ids do not match"));
        }
        index += 2;
    }
    Ok(())
}

fn tool_uses(message: &Message) -> HashSet<ToolId> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn tool_results(message: &Message) -> HashSet<ToolId> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn invalid(message: impl Into<String>) -> ContextError {
    ContextError::InvalidProjection {
        message: Text::from(message.into()),
    }
}

fn watermark_message(seq: Seq, projection: &Projection) -> String {
    format!(
        "entry for event {} is beyond the materialized watermark {}",
        seq.get(),
        projection.materialized_through.get()
    )
}

fn duplicate_source_message(seq: Seq) -> String {
    format!("duplicate projection source for event {}", seq.get())
}

#[cfg(test)]
mod tests {
    use agnes_history::Seq;
    use agnes_message::{ContentBlock, Message, Role, Text};

    use super::{
        CurrentTurn, ProjectedEntry, ProjectedSource, Projection, ProjectionMode,
        validate_projection,
    };

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: Text::from(text),
            }],
        }
    }

    #[test]
    fn validate_projection_rejects_overlapping_superseded_ranges() {
        let projection = Projection {
            entries: Vec::new(),
            superseded: vec![
                super::SeqRange {
                    start: Seq::START,
                    end: Seq::from(3),
                },
                super::SeqRange {
                    start: Seq::from(3),
                    end: Seq::from(4),
                },
            ],
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(4),
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::from(4), None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_retained_superseded_entry() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Event(Seq::START),
                message: message(Role::User, "one"),
            }],
            superseded: vec![super::SeqRange {
                start: Seq::START,
                end: Seq::START,
            }],
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_duplicate_sequence_across_kinds() {
        let projection = Projection {
            entries: vec![
                ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "one"),
                },
                ProjectedEntry {
                    source: ProjectedSource::Downstream(Seq::START),
                    message: message(Role::User, "two"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_rewritten_current_prompt() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Event(Seq::from(2)),
                message: message(Role::User, "rewritten"),
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };
        let known = [(Seq::from(2), message(Role::User, "original"))];
        let current = CurrentTurn {
            turn_start: Seq::START,
            messages: &known,
            prompt_seq: Some(Seq::from(2)),
            rewrite: super::CurrentTurnRewrite::Forbidden,
        };

        assert!(
            validate_projection(
                &projection,
                Seq::from(2),
                Some(&current),
                ProjectionMode::Restore,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_materialized_request_ending_with_assistant() {
        let projection = Projection {
            entries: vec![
                ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "prompt"),
                },
                ProjectedEntry {
                    source: ProjectedSource::Downstream(Seq::from(2)),
                    message: message(Role::Assistant, "answer"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Materialize,)
                .is_err()
        );
        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Restore).is_ok()
        );
    }

    #[test]
    fn validate_projection_rejects_an_orphan_tool_result() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Event(Seq::START),
                message: Message {
                    role: Role::User,
                    content: vec![agnes_message::ContentBlock::ToolResult {
                        tool_use_id: agnes_message::ToolId::try_from("call_1").unwrap(),
                        content: Text::from("orphan"),
                        is_error: false,
                    }],
                },
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_allows_appended_entries_when_materializing() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Appended(0),
                message: message(Role::User, "summary"),
            }],
            superseded: vec![super::SeqRange {
                start: Seq::START,
                end: Seq::START,
            }],
            appended: vec![agnes_history::DownstreamEvent {
                kind: Text::from(crate::COMPACTION_KIND),
                payload: serde_json::json!({}),
            }],
            summarized_through: Some(Seq::START),
            materialized_through: Seq::START,
            usage: agnes_provider::Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Materialize).is_ok()
        );
        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_an_out_of_range_appended_index() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Appended(1),
                message: message(Role::User, "summary"),
            }],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Materialize)
                .is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_out_of_order_entries() {
        let projection = Projection {
            entries: vec![
                ProjectedEntry {
                    source: ProjectedSource::Event(Seq::from(2)),
                    message: message(Role::User, "two"),
                },
                ProjectedEntry {
                    source: ProjectedSource::Event(Seq::START),
                    message: message(Role::User, "one"),
                },
            ],
            superseded: Vec::new(),
            appended: Vec::new(),
            summarized_through: None,
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::from(2), None, ProjectionMode::Restore).is_err()
        );
    }

    #[test]
    fn validate_projection_rejects_a_retained_superseded_downstream_entry() {
        let projection = Projection {
            entries: vec![ProjectedEntry {
                source: ProjectedSource::Downstream(Seq::from(2)),
                message: message(Role::User, "summary"),
            }],
            superseded: vec![super::SeqRange {
                start: Seq::START,
                end: Seq::from(2),
            }],
            appended: Vec::new(),
            summarized_through: Some(Seq::from(2)),
            materialized_through: Seq::from(2),
            usage: agnes_provider::Usage::default(),
        };

        let error = validate_projection(&projection, Seq::from(2), None, ProjectionMode::Restore)
            .expect_err("a superseded downstream entry must not be retained");
        assert!(
            error
                .to_string()
                .contains("retained downstream entry 2 falls in a superseded range"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn validate_projection_rejects_duplicate_appended_indices() {
        let projection = Projection {
            entries: vec![
                ProjectedEntry {
                    source: ProjectedSource::Appended(0),
                    message: message(Role::User, "one"),
                },
                ProjectedEntry {
                    source: ProjectedSource::Appended(0),
                    message: message(Role::Assistant, "two"),
                },
            ],
            superseded: Vec::new(),
            appended: vec![agnes_history::DownstreamEvent {
                kind: Text::from(crate::COMPACTION_KIND),
                payload: serde_json::json!({}),
            }],
            summarized_through: None,
            materialized_through: Seq::START,
            usage: agnes_provider::Usage::default(),
        };

        assert!(
            validate_projection(&projection, Seq::START, None, ProjectionMode::Materialize)
                .is_err()
        );
    }
}
