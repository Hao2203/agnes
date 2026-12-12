//! Observing a turn while it runs.
//!
//! [`AgentEvent`] is the stable, serializable view of a turn. Hosts that need
//! a machine-readable stream serialize one event per line; interactive hosts
//! render the same events. [`TurnObserver`] is the callback seam the turn
//! engine writes to.

use agnes_history::Seq;
use agnes_message::{Text, ToolId, ToolName};
use agnes_provider::{StopReason, Usage};
use agnes_runtime::RequestContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An observation emitted while a turn runs.
///
/// The enum is `non_exhaustive` so new events can be added without breaking
/// observers. Serialization uses a `type` tag, one JSON object per event.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// A session started. Emitted by the host, not by the turn engine.
    SessionStarted {
        /// Host-defined session identifier.
        session_id: String,
        /// Model identifier the session uses.
        model: String,
    },
    /// A fragment of assistant text.
    AssistantDelta {
        /// The fragment.
        text: Text,
    },
    /// The model requested a tool.
    ToolStarted {
        /// Provider-assigned call identifier.
        id: ToolId,
        /// Requested tool.
        name: ToolName,
        /// Arguments supplied by the model.
        input: Value,
    },
    /// A tool returned.
    ToolFinished {
        /// Provider-assigned call identifier.
        id: ToolId,
        /// Requested tool.
        name: ToolName,
        /// Tool output, or the error message it returned.
        output: Text,
        /// Whether the tool failed.
        is_error: bool,
    },
    /// Token usage of one provider round trip.
    Usage {
        /// Usage reported by the provider.
        usage: Usage,
    },
    /// The model stopped without requesting more tools.
    TurnFinished {
        /// Why the model stopped.
        stop_reason: StopReason,
    },
    /// A context policy is about to replace history with a summary.
    CompactionStarted {
        /// Why compaction ran.
        trigger: crate::Trigger,
        /// Sequence of the current turn's `TurnStarted`.
        turn_start: Seq,
    },
    /// A compaction checkpoint was written.
    CompactionFinished {
        /// Ranges replaced by the summary.
        superseded: Vec<crate::SeqRange>,
        /// Last sequence covered by the summary.
        summarized_through: Option<Seq>,
        /// Usage spent producing the summary.
        usage: Usage,
    },
    /// The turn failed.
    Error {
        /// Rendered failure.
        message: Text,
        /// Tokens consumed before the failure.
        usage: Usage,
    },
    /// The final answer text.
    Result {
        /// Text produced by the final model response.
        text: Text,
    },
}

impl AgentEvent {
    /// Builds the session-start event a host emits once per session.
    ///
    /// The turn engine cannot emit this itself: a session spans many turns and
    /// belongs to the host that started it.
    #[must_use]
    pub fn session_started(session_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self::SessionStarted {
            session_id: session_id.into(),
            model: model.into(),
        }
    }
}

/// Receives [`AgentEvent`]s while a turn runs.
///
/// Implementations run inline on the turn task for every streamed fragment, so
/// they must be cheap and non-blocking. In particular, do not write to a
/// terminal, file, or network from `on_event`; forward the event to a channel
/// and render it on another task instead.
///
/// The [`RequestContext`] is the one the turn was started with. It carries the
/// trace identifier, deadline, cancellation signal, and host extensions, so a
/// host can correlate events with its own request handling.
pub trait TurnObserver: Send + Sync {
    /// Handles one event.
    fn on_event(&self, context: &RequestContext, event: &AgentEvent);
}

#[cfg(test)]
mod tests {
    use super::AgentEvent;
    use agnes_message::{Text, ToolId, ToolName};
    use agnes_provider::{StopReason, Usage};

    #[test]
    fn events_serialize_with_a_type_tag() {
        let event = AgentEvent::AssistantDelta {
            text: Text::from("hi"),
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "assistant_delta");
        assert_eq!(value["text"], "hi");
    }

    #[test]
    fn tool_events_round_trip() {
        let event = AgentEvent::ToolFinished {
            id: ToolId::try_from("call_1").unwrap(),
            name: ToolName::try_from("Read").unwrap(),
            output: Text::from("contents"),
            is_error: false,
        };
        let encoded = serde_json::to_string(&event).unwrap();
        let decoded: AgentEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);
    }

    #[test]
    fn stop_reasons_serialize_as_snake_case() {
        let value = serde_json::to_value(StopReason::MaxTokens).unwrap();
        assert_eq!(value, "max_tokens");
    }

    #[test]
    fn usage_events_carry_counts() {
        let event = AgentEvent::Usage {
            usage: Usage {
                input_tokens: 3,
                output_tokens: 5,
            },
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["usage"]["input_tokens"], 3);
        assert_eq!(value["usage"]["output_tokens"], 5);
    }
}
