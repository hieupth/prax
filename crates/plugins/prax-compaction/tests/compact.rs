//! Compaction end-to-end: threshold triggers, marker lands, projection
//! shrinks, mid-step refuses, log never rewritten.

use std::sync::Arc;

use prax_compaction::compact::{CompactionPolicy, CompactionService};
use prax_contract::llm::{ContentBlock, RequestMessage, TokenUsage};
use prax_contract::session::Summarizer;
use prax_contract::session::{
    AssistantSurface, CompactionError, DerivedSurface, SessionEventData, SurfaceOp,
};
use prax_contract::session::{StepId, TurnId};
use prax_contract::tool::ToolCallId;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_sessions::projection;

struct ScriptedSummary;

impl Summarizer for ScriptedSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [prax_contract::session::SessionEvent],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, CompactionError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok("structured summary: goals, work done, decisions, open threads".to_owned())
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

/// RED (round 4): the threshold estimate summed the WHOLE durable log,
/// and the marker never reset the sum — so every post-turn pass saw the
/// pre-compaction tokens forever and re-compacted once a turn for the
/// life of the session (one summarizer call per turn). The estimate
/// must read the model-visible surface the way the projection fold
/// does: events after the latest marker's `through_seq`, plus the
/// marker summary that replaces the summarized prefix.
#[tokio::test]
async fn after_a_committed_marker_a_small_tail_does_not_re_compact() {
    let service = service(100, 2);
    let handle = session_with(vec![
        user_event_data("old question"),
        assistant_event_with_usage(TurnId(1), StepId(1), 50),
        assistant_event_with_usage(TurnId(1), StepId(2), 60),
    ]);
    assert!(
        service.should_compact(&handle),
        "137 counted tokens > 100 threshold"
    );
    service.compact(&handle).await.expect("compacts");
    handle
        .append(vec![user_event_data("new question")], now_millis())
        .expect("appends");
    assert!(
        !service.should_compact(&handle),
        "the visible surface is the marker summary plus one small ask — \
         the summarized prefix must not keep the threshold crossed"
    );
}

/// The marker summary RIDES the estimate: it is the message that opens
/// the model surface after the fold, so a summary that alone crosses
/// the threshold keeps the trigger honest (a genuinely oversized
/// surface is reported as one, not hidden by the compaction).
#[tokio::test]
async fn the_marker_summary_counts_toward_the_visible_estimate() {
    struct LongSummary;
    impl Summarizer for LongSummary {
        fn summarize<'a>(
            &'a self,
            _events: &'a [prax_contract::session::SessionEvent],
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, CompactionError>> + Send + 'a>,
        > {
            Box::pin(async move {
                // ~480 bytes ≈ 120 estimated tokens > the 100 threshold.
                Ok("decision ".repeat(48))
            })
        }
    }
    let service = CompactionService::new(
        Arc::new(LongSummary),
        CompactionPolicy {
            threshold_tokens: 100,
            min_events: 2,
        },
    );
    let handle = session_with(vec![
        user_event_data("old question"),
        assistant_event_with_usage(TurnId(1), StepId(1), 10),
    ]);
    service.compact(&handle).await.expect("compacts");
    handle
        .append(vec![user_event_data("new question")], now_millis())
        .expect("appends");
    assert!(
        service.should_compact(&handle),
        "the summary the model actually sees crossed the threshold: \
         the estimate must not hide it behind the pre-marker tokens"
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

/// A summarizer that refuses — the honest shape of an unreachable
/// model, which the REAL `LlmSummarizer` reports instead of degrading
/// to a placeholder sentence.
struct RefusingSummary;

impl Summarizer for RefusingSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [prax_contract::session::SessionEvent],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, CompactionError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Err(CompactionError::SummaryFailed {
                detail: "the model could not be reached: 401 unauthorized".to_owned(),
            })
        })
    }
}

/// A refused summary fails the compaction with the NAMED error and
/// commits NOTHING: zero `Compaction` markers in the log, and the
/// projection still serves the earlier turns exactly as before the
/// attempt. RED in two stages on the pre-fix tree: the refusal could
/// not even be expressed on the infallible seam, and on the
/// signature-only intermediate tree `compact` still committed a
/// placeholder marker (an `Ok`, one marker, retired turns).
#[tokio::test]
async fn a_refused_summary_commits_nothing_and_the_turns_survive() {
    let service = CompactionService::new(
        Arc::new(RefusingSummary),
        CompactionPolicy {
            threshold_tokens: 100,
            min_events: 2,
        },
    );
    let handle = session_with(vec![
        user_event_data("old question 1"),
        assistant_event_with_usage(TurnId(1), StepId(1), 50),
        user_event_data("old question 2"),
        assistant_event_with_usage(TurnId(1), StepId(2), 60),
    ]);

    let error = service
        .compact(&handle)
        .await
        .expect_err("the refused summary fails the compaction");
    assert!(
        matches!(error, CompactionError::SummaryFailed { .. }),
        "the failure is the named summary refusal: {error:?}"
    );

    let events = handle.events(None);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.data, SessionEventData::Compaction { .. }))
            .count(),
        0,
        "zero Compaction markers: nothing was committed"
    );
    assert_eq!(
        events.len(),
        4,
        "the four originals, nothing appended on the failed attempt"
    );
    let folded = projection::fold(&events);
    assert_eq!(
        folded.messages.len(),
        4,
        "the projection still serves every earlier turn"
    );
    let rendered = format!("{:?}", folded.messages);
    assert!(
        rendered.contains("old question 1") && rendered.contains("old question 2"),
        "the turns survive verbatim: {rendered}"
    );
}
