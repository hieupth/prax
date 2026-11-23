//! Projection tests for the compaction marker: after a marker the
//! model-visible surface is the summary plus post-cutoff events — the
//! summarized prefix must never reappear. The log itself is never
//! rewritten; only this fold changes.

use std::sync::Arc;

use prax_contract::llm::{ContentBlock, RequestMessage};
use prax_contract::session::{
    AssistantSurface, AttemptId, CompactionId, DerivedSurface, SessionEventData, SessionSeq,
    StepId, SurfaceOp, TurnId,
};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

fn user_message(text: &str) -> SessionEventData {
    SessionEventData::UserMessage {
        message: RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
        },
        surface: DerivedSurface {
            op: SurfaceOp::Append,
            source_event_seqs: vec![],
        },
    }
}

fn assistant_message(text: &str, turn: TurnId, step: StepId) -> SessionEventData {
    SessionEventData::AssistantMessage {
        turn,
        step,
        attempt: AttemptId(1),
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        usage: None,
        surface: AssistantSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn compaction_marker(through_seq: SessionSeq, summary: &str) -> SessionEventData {
    SessionEventData::Compaction {
        compaction: CompactionId(uuid::Uuid::new_v4()),
        through_seq,
        summary: summary.to_owned(),
    }
}

fn session_with(events: Vec<SessionEventData>) -> prax_sessions::core::SessionHandle {
    let core = SessionCore::new(Arc::new(InMemorySink::new()));
    let handle = core.create(None, now_millis()).expect("creates");
    if !events.is_empty() {
        handle.append(events, now_millis()).expect("commits");
    }
    handle
}

fn rendered(projection: &prax_sessions::projection::Projection) -> Vec<String> {
    projection
        .messages
        .iter()
        .map(|message| format!("{message:?}"))
        .collect()
}

/// After a marker, the folded view is the summary plus ONLY the
/// post-cutoff events — the pre-cutoff transcript is gone from the
/// model surface (this is what the agent loop replays each step).
#[test]
fn projection_after_compaction_marker_shows_summary_plus_post_cutoff() {
    let handle = session_with(vec![
        user_message("old question"),
        assistant_message("old answer", TurnId(1), StepId(1)),
        user_message("another old question"),
        assistant_message("another old answer", TurnId(1), StepId(2)),
    ]);
    // The marker names everything committed so far (seq 3), exactly as
    // the compaction service writes it.
    handle
        .append(
            vec![compaction_marker(
                SessionSeq(3),
                "SUMMARY: goals, work done, open threads",
            )],
            now_millis(),
        )
        .expect("commits the marker");
    handle
        .append(
            vec![
                user_message("new question"),
                assistant_message("new answer", TurnId(2), StepId(1)),
            ],
            now_millis(),
        )
        .expect("commits the tail");

    let projection = handle.projection();
    let rendered = rendered(&projection);
    assert_eq!(
        projection.messages.len(),
        3,
        "summary + the two post-cutoff messages only: {rendered:?}"
    );
    assert!(
        matches!(
            &projection.messages[0],
            RequestMessage::System { text } if text.contains("SUMMARY")
        ),
        "the summary is the model-visible marker: {rendered:?}"
    );
    assert!(
        rendered[1].contains("new question"),
        "the post-cutoff tail folds normally: {rendered:?}"
    );
    assert!(
        rendered[2].contains("new answer"),
        "the post-cutoff tail folds normally: {rendered:?}"
    );

    // Determinism: replaying the same log folds identically.
    let events = handle.events(None);
    assert_eq!(
        prax_sessions::projection::fold(&events),
        prax_sessions::projection::fold(&events),
        "replay determinism"
    );
}

/// Nothing summarized ever reappears: not the pre-cutoff prefix, and —
/// after a second marker — not the first summary or the events between
/// the markers either. Only the latest summary and its tail survive.
#[test]
fn pre_cutoff_events_do_not_reappear_after_marker() {
    let handle = session_with(vec![
        user_message("pre-cutoff question"),
        assistant_message("pre-cutoff answer", TurnId(1), StepId(1)),
    ]);
    handle
        .append(
            vec![compaction_marker(SessionSeq(1), "SUMMARY 1")],
            now_millis(),
        )
        .expect("commits the first marker");
    handle
        .append(vec![user_message("between markers")], now_millis())
        .expect("commits between the markers");
    // The second marker summarizes everything through the event before
    // it — including the first summary and the between-marker event.
    handle
        .append(
            vec![compaction_marker(SessionSeq(3), "SUMMARY 2 (latest)")],
            now_millis(),
        )
        .expect("commits the second marker");
    handle
        .append(vec![user_message("post-cutoff question")], now_millis())
        .expect("commits the tail");

    let projection = handle.projection();
    let rendered = rendered(&projection);
    assert_eq!(
        projection.messages.len(),
        2,
        "latest summary + the post-cutoff message only: {rendered:?}"
    );
    assert!(
        matches!(
            &projection.messages[0],
            RequestMessage::System { text } if text.contains("SUMMARY 2 (latest)")
        ),
        "the latest summary wins: {rendered:?}"
    );
    for stale in [
        "pre-cutoff question",
        "pre-cutoff answer",
        "SUMMARY 1",
        "between markers",
    ] {
        assert!(
            !rendered.iter().any(|message| message.contains(stale)),
            "summarized history must not reappear ({stale}): {rendered:?}"
        );
    }
    assert!(
        rendered[1].contains("post-cutoff question"),
        "the post-cutoff tail folds normally: {rendered:?}"
    );
}

/// Without a marker the fold is the plain message surface (the
/// pre-compaction contract, unchanged).
#[test]
fn no_marker_means_the_full_log_folds() {
    let handle = session_with(vec![
        user_message("a"),
        assistant_message("b", TurnId(1), StepId(1)),
        user_message("c"),
    ]);
    let projection = handle.projection();
    assert_eq!(
        projection.messages.len(),
        3,
        "no marker: every message-carrying event is visible"
    );
    assert!(
        !projection
            .messages
            .iter()
            .any(|message| matches!(message, RequestMessage::System { .. })),
        "no summary marker was injected"
    );
}
