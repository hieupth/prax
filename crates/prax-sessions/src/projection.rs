//! The model-visible projection: folding the committed log into the
//! messages a model actually sees.
//!
//! The durable log is truth; this projection is a *view*. Only
//! message-carrying events are visible; lifecycle, ledger, and lineage
//! events stay internal. (Compaction, added later, changes this fold —
//! never the log.)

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
    for event in events {
        match &event.data {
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
