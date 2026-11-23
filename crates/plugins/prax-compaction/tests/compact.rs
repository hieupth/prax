//! Compaction end-to-end: threshold triggers, marker lands, projection
//! shrinks, mid-step refuses, log never rewritten.

use std::sync::Arc;

use prax_compaction::compact::{CompactionPolicy, CompactionService};
use prax_contract::llm::{ContentBlock, RequestMessage, TokenUsage};
use prax_contract::session::Summarizer;
use prax_contract::session::{AssistantSurface, DerivedSurface, SessionEventData, SurfaceOp};
use prax_contract::session::{StepId, TurnId};
use prax_contract::tool::ToolCallId;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_sessions::projection;

struct ScriptedSummary;

impl Summarizer for ScriptedSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [prax_contract::session::SessionEvent],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
        Box::pin(async move {
            "structured summary: goals, work done, decisions, open threads".to_owned()
        })
    }
}

fn user_event_data(text: &str) -> SessionEventData {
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

fn assistant_event_with_usage(turn: TurnId, step: StepId, tokens: u64) -> SessionEventData {
    SessionEventData::AssistantMessage {
        turn,
        step,
        attempt: prax_contract::session::AttemptId(1),
        content: vec![ContentBlock::Text {
            text: format!("answer with {tokens} tokens"),
        }],
        usage: Some(TokenUsage {
            input: tokens,
            output: tokens / 4,
            ..TokenUsage::default()
        }),
        surface: AssistantSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn service(threshold: u64, min_events: usize) -> CompactionService {
    let _ = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    CompactionService::new(
        Arc::new(ScriptedSummary),
        CompactionPolicy {
            threshold_tokens: threshold,
            min_events,
        },
    )
}

fn session_with(events: Vec<SessionEventData>) -> prax_contract::session::SessionHandle {
    let core: Arc<dyn prax_contract::session::SessionStore> =
        Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let handle = core.create(None, now_millis()).expect("session");
    if !events.is_empty() {
        handle.append(events, now_millis()).expect("appends");
    }
    handle
}

#[tokio::test]
async fn threshold_triggers_and_marker_lands_in_the_log() {
    let service = service(100, 2);
    let handle = session_with(vec![
        user_event_data("hello"),
        assistant_event_with_usage(TurnId(1), StepId(1), 50),
        assistant_event_with_usage(TurnId(1), StepId(2), 60),
    ]);
    assert!(
        service.should_compact(&handle),
        "110 tokens > 100 threshold"
    );
    let compaction = service.compact(&handle).await.expect("compacts");
    assert!(!compaction.0.is_nil());

    // The marker is the LAST event; the originals are untouched.
    let events = handle.events(None);
    let last = events.last().expect("has events");
    assert!(matches!(
        &last.data,
        SessionEventData::Compaction { compaction, .. } if compaction.0 == compaction.0
    ));
    assert_eq!(events.len(), 4, "3 originals + 1 marker, nothing removed");
}

#[tokio::test]
async fn below_threshold_and_too_short_do_not_compact() {
    let service = service(100, 2);
    let short = session_with(vec![user_event_data("hi")]);
    assert!(!service.should_compact(&short));
    let error = service.compact(&short).await.expect_err("too short");
    assert!(matches!(
        error,
        prax_compaction::compact::CompactionError::TooShort
    ));

    let enough_but_low = session_with(vec![
        user_event_data("q1"),
        assistant_event_with_usage(TurnId(1), StepId(1), 10),
        user_event_data("q2"),
        assistant_event_with_usage(TurnId(1), StepId(2), 10),
    ]);
    assert!(!service.should_compact(&enough_but_low), "20 < 100");
}

#[tokio::test]
async fn mid_step_compaction_is_refused() {
    let service = service(1, 2);
    let handle = session_with(vec![
        user_event_data("go"),
        SessionEventData::ToolCall {
            turn: TurnId(1),
            step: StepId(1),
            call: ToolCallId("call-open".to_owned()),
            name: "tool-shell/bash".to_owned(),
            arguments: "{}".to_owned(),
        },
    ]);
    let error = service.compact(&handle).await.expect_err("open tool call");
    assert!(matches!(
        error,
        prax_compaction::compact::CompactionError::UnsafeBoundary
    ));
}

#[tokio::test]
async fn projection_shrinks_after_compaction() {
    let handle = session_with(vec![
        user_event_data("old question 1"),
        assistant_event_with_usage(TurnId(1), StepId(1), 50),
        user_event_data("old question 2"),
        assistant_event_with_usage(TurnId(1), StepId(2), 60),
    ]);
    let before = projection::fold(&handle.events(None));
    assert_eq!(before.messages.len(), 4, "full log visible before");

    let service = service(100, 2);
    service.compact(&handle).await.expect("compacts");
    handle
        .append(vec![user_event_data("new question")], now_millis())
        .expect("appends");

    // The one fold (prax-sessions): the summarized prefix is replaced
    // by the summary, then the post-cutoff tail.
    let after = projection::fold(&handle.events(None));
    assert_eq!(
        after.messages.len(),
        2,
        "summary + the post-cutoff message, nothing else"
    );
    assert!(
        matches!(
            &after.messages[0],
            RequestMessage::System { text } if text.contains("structured summary")
        ),
        "the summary is the model-visible marker"
    );
    let rendered = format!("{:?}", after.messages);
    assert!(rendered.contains("new question"));
    assert!(
        !rendered.contains("old question"),
        "the summarized prefix must not reappear"
    );
}

#[tokio::test]
async fn replay_through_marker_is_deterministic() {
    let handle = session_with(vec![
        user_event_data("q1"),
        assistant_event_with_usage(TurnId(1), StepId(1), 80),
    ]);
    let service = service(50, 2);
    service.compact(&handle).await.expect("compacts");
    handle
        .append(vec![user_event_data("q2")], now_millis())
        .expect("appends");

    let first = projection::fold(&handle.events(None));
    let second = projection::fold(&handle.events(None));
    assert_eq!(first, second, "replay determinism");
    assert_eq!(first.messages.len(), 2, "summary + the post-cutoff ask");
    assert!(
        matches!(&first.messages[0], RequestMessage::System { .. }),
        "the marker's summary opens the surface"
    );
}

/// The duplicate fold is gone: `prax-sessions::projection::fold` is the
/// one compaction-aware fold, so `src/project.rs` must not exist — a
/// second copy had zero production callers and drifted in wording.
#[test]
fn compaction_duplicate_fold_is_gone() {
    let duplicate = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/project.rs");
    assert!(
        !duplicate.exists(),
        "{duplicate:?} must not exist: the compaction-aware fold lives in \
         prax-sessions::projection, not in a drifting duplicate"
    );
}
