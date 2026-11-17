//! The compacting projection: summary + tail, never the full log.

use prax_contract::llm::{ContentBlock, ContentBlocks, RequestMessage};
use prax_contract::session::{SessionEvent, SessionEventData as SessionDataEvent};

/// The compacting projection fold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactProjection {
    /// The latest compaction summary ("" before the first marker).
    pub summary: String,
    /// Model-visible messages after the latest compaction cutoff.
    pub messages: Vec<RequestMessage>,
    /// The cutoff seq of the latest compaction.
    pub cutoff: Option<u64>,
}

/// Fold events into the compacting projection: after a `Compaction`
/// marker, everything at or before `through_seq` is replaced by the
/// summary; later events fold normally.
#[must_use]
pub fn fold(events: &[SessionEvent]) -> CompactProjection {
    let mut projection = CompactProjection::default();
    for event in events {
        match &event.data {
            SessionDataEvent::Compaction {
                through_seq,
                summary,
                ..
            } => {
                projection.summary.clone_from(summary);
                projection.cutoff = Some(through_seq.0);
                projection.messages.clear();
            }
            _ if projection
                .cutoff
                .is_some_and(|cutoff| event.seq.0 <= cutoff) =>
            {
                // Pre-cutoff after a later marker — already summarized.
            }
            _ => fold_event_into(&event.data, &mut projection.messages),
        }
    }
    projection
}

fn fold_event_into(data: &SessionDataEvent, messages: &mut Vec<RequestMessage>) {
    match data {
        SessionDataEvent::UserMessage { message, .. } => messages.push(message.clone()),
        SessionDataEvent::SystemMessage { message, .. } => {
            messages.push(RequestMessage::System {
                text: message.clone(),
            });
        }
        SessionDataEvent::AssistantMessage { content, .. } => {
            messages.push(RequestMessage::Assistant {
                content: content.clone(),
            });
        }
        SessionDataEvent::ToolResult { call, outcome, .. } => {
            messages.push(outcome_message(call, outcome));
        }
        _ => {}
    }
}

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
        ToolOutcome::NotStarted => refused(call, "tool was rejected before dispatch"),
        ToolOutcome::UnknownEffect { operation, .. } => refused(
            call,
            &format!("effect of operation {} is uncertain", operation.0),
        ),
        _ => refused(call, "settled"),
    }
}

fn refused(call: &prax_contract::tool::ToolCallId, reason: &str) -> RequestMessage {
    let content: ContentBlocks = vec![ContentBlock::Text {
        text: reason.to_owned(),
    }];
    RequestMessage::ToolResult {
        call: call.clone(),
        content,
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::session::{AssistantSurface, Timestamp};
    use prax_contract::session::{CompactionId, SessionSeq, TurnId};

    fn seq(n: u64) -> SessionSeq {
        SessionSeq(n)
    }

    fn user_event(n: u64, text: &str) -> SessionEvent {
        SessionEvent {
            seq: seq(n),
            time: Timestamp(0),
            data: SessionDataEvent::UserMessage {
                message: RequestMessage::User {
                    content: vec![ContentBlock::Text {
                        text: text.to_owned(),
                    }],
                },
                surface: prax_contract::session::DerivedSurface {
                    op: prax_contract::session::SurfaceOp::Append,
                    source_event_seqs: vec![],
                },
            },
        }
    }

    fn compaction_event(n: u64, through: u64, summary: &str) -> SessionEvent {
        SessionEvent {
            seq: seq(n),
            time: Timestamp(0),
            data: SessionDataEvent::Compaction {
                compaction: CompactionId(uuid::Uuid::new_v4()),
                through_seq: seq(through),
                summary: summary.to_owned(),
            },
        }
    }

    #[test]
    fn marker_replaces_prefix_with_summary() {
        let events = vec![
            user_event(0, "old question"),
            compaction_event(1, 0, "SUMMARY: the user asked, we answered"),
            user_event(2, "new question"),
        ];
        let projection = fold(&events);
        assert_eq!(projection.summary, "SUMMARY: the user asked, we answered");
        assert_eq!(projection.cutoff, Some(0));
        assert_eq!(
            projection.messages.len(),
            1,
            "only the post-cutoff user message"
        );
        assert!(
            format!("{:?}", projection.messages[0]).contains("new question"),
            "the tail folds normally"
        );
    }

    #[test]
    fn replay_is_deterministic_across_markers() {
        let events = vec![
            user_event(0, "first"),
            user_event(1, "second"),
            compaction_event(2, 1, "SUMMARY: two questions"),
            user_event(3, "third"),
        ];
        let first = fold(&events);
        let second = fold(&events);
        assert_eq!(first, second, "replay determinism");
        assert_eq!(first.messages.len(), 1);
        assert_eq!(first.summary, "SUMMARY: two questions");
    }

    #[test]
    fn no_marker_means_full_log() {
        let events = vec![user_event(0, "a"), user_event(1, "b")];
        let projection = fold(&events);
        assert_eq!(projection.cutoff, None);
        assert_eq!(projection.messages.len(), 2);
    }

    #[test]
    fn multiple_markers_keep_only_the_latest() {
        let events = vec![
            user_event(0, "v1"),
            compaction_event(1, 0, "SUMMARY 1"),
            user_event(2, "after first"),
            compaction_event(3, 2, "SUMMARY 2 (newer)"),
            user_event(4, "after second"),
        ];
        let projection = fold(&events);
        assert_eq!(projection.summary, "SUMMARY 2 (newer)");
        assert_eq!(projection.cutoff, Some(2));
        assert_eq!(projection.messages.len(), 1);
        assert!(format!("{:?}", projection.messages[0]).contains("after second"));
    }

    #[test]
    fn lifecycle_events_stay_internal() {
        let events = vec![
            user_event(0, "q"),
            SessionEvent {
                seq: seq(1),
                time: Timestamp(0),
                data: SessionDataEvent::TurnStart { turn: TurnId(1) },
            },
            compaction_event(2, 1, "SUMMARY"),
            SessionEvent {
                seq: seq(3),
                time: Timestamp(0),
                data: SessionDataEvent::TurnEnd {
                    turn: TurnId(1),
                    reason: prax_contract::session::TurnEndReason::Completed,
                },
            },
        ];
        let projection = fold(&events);
        assert_eq!(projection.messages.len(), 0, "lifecycle stays internal");
    }

    #[test]
    fn assistant_surface_ignored() {
        let _ = AssistantSurface {
            op: prax_contract::session::SurfaceOp::Append,
        };
    }
}
