//! The model-visible projection: folding the committed log into the
//! messages a model actually sees.
//!
//! The durable log is truth; this projection is a *view*. Only
//! message-carrying events are visible; lifecycle, ledger, and lineage
//! events stay internal.
//!
//! A `Compaction` marker changes the *view*, never the log: every
//! already-folded event at or before `through_seq` is dropped and the
//! marker's summary enters the surface as a system message, so the
//! model sees `[summary] + [events after the cutoff]`. This is the one
//! compaction-aware fold — the compaction plugin (`prax-compaction`)
//! writes the marker and documents the same invariant, and has no fold
//! of its own.

use prax_contract::llm::{ContentBlock, ContentBlocks, RequestMessage};
use prax_contract::session::{SessionEvent, SessionEventData};

/// What the model sees of one session: ordered messages plus the last
/// committed assistant text for quick display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Projection {
    /// Model-visible messages in commit order.
    pub messages: Vec<RequestMessage>,
}

/// Fold committed events into the projection.
#[must_use]
pub fn fold(events: &[SessionEvent]) -> Projection {
    let mut messages = Vec::new();
    // Cutoff seq of the latest `Compaction` marker: everything at or
    // before it is summarized and must not reach the model again.
    let mut cutoff: Option<u64> = None;
    for event in events {
        // A pre-cutoff event meeting this fold after its marker (an
        // unordered slice) is already summarized — never model-visible.
        if cutoff.is_some_and(|cutoff| event.seq.0 <= cutoff) {
            continue;
        }
        match &event.data {
            SessionEventData::Compaction {
                through_seq,
                summary,
                ..
            } => {
                // The marker replaces the summarized prefix: the surface
                // becomes the summary, then whatever commits after it.
                messages.clear();
                messages.push(RequestMessage::System {
                    text: summary.clone(),
                });
                cutoff = Some(through_seq.0);
            }
            SessionEventData::UserMessage { message, .. } => messages.push(message.clone()),
            SessionEventData::SystemMessage { message, .. } => {
                messages.push(RequestMessage::System {
                    text: message.clone(),
                });
            }
            SessionEventData::AssistantMessage { content, .. } => {
                messages.push(RequestMessage::Assistant {
                    content: content.clone(),
                });
            }
            SessionEventData::ToolResult { call, outcome, .. } => {
                messages.push(outcome_message(call, outcome));
            }
            // Settled non-visible attempts, lifecycle, ledger, and lineage
            // events stay internal: durable truth, not model surface.
            _ => {}
        }
    }
    Projection { messages }
}

/// Render one tool settlement as the model-visible tool-result message.
fn outcome_message(
    call: &prax_contract::tool::ToolCallId,
    outcome: &prax_contract::tool::ToolOutcome,
) -> RequestMessage {
    use prax_contract::tool::ToolOutcome;
    match outcome {
        ToolOutcome::Succeeded { content, .. } => RequestMessage::ToolResult {
            call: call.clone(),
            content: content.clone(),
            is_error: false,
        },
        ToolOutcome::Failed { content, .. } => RequestMessage::ToolResult {
            call: call.clone(),
            content: content.clone(),
            is_error: true,
        },
        ToolOutcome::NotStarted => RequestMessage::ToolResult {
            call: call.clone(),
            content: refused("tool was rejected before dispatch"),
            is_error: true,
        },
        ToolOutcome::UnknownEffect { operation, .. } => RequestMessage::ToolResult {
            call: call.clone(),
            content: refused(&format!(
                "tool effect is uncertain (operation {}); do not assume failure or success",
                operation.0
            )),
            is_error: true,
        },
        _ => RequestMessage::ToolResult {
            call: call.clone(),
            content: refused("tool settlement of an unknown kind; do not assume anything"),
            is_error: true,
        },
    }
}

fn refused(reason: &str) -> ContentBlocks {
    vec![ContentBlock::Text {
        text: reason.to_owned(),
    }]
}
