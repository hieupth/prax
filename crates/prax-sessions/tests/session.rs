//! Session behavior tests, mapped one-to-one to DSH `session` behaviors
//! (see PORTING.md for the mapping table).

use std::sync::Arc;

use prax_contract::llm::{ContentBlock, ContentBlocks, RequestMessage};
use prax_contract::session::SessionSeq;
use prax_contract::session::TurnId;
use prax_contract::session::{AttemptId, StepId};
use prax_contract::session::{DerivedSurface, SessionEventData, SurfaceOp, Timestamp};
use prax_contract::tool::ToolCallId;
use prax_contract::tool::ToolOutcome;
use prax_contract::wire;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};

fn user_message(text: &str) -> SessionEventData {
    SessionEventData::UserMessage {
        message: RequestMessage::User {
            content: ContentBlocks::from(vec![ContentBlock::Text {
                text: text.to_owned(),
            }]),
        },
        surface: DerivedSurface {
            op: SurfaceOp::Append,
            source_event_seqs: vec![],
        },
    }
}

/// DSH: "seq = log.length contiguity contract" + whole-batch commit.
#[test]
fn batch_assigns_contiguous_seqs_or_nothing() {
    let core = SessionCore::new(Arc::new(InMemorySink::new()));
    let session = core.create(None, now_millis()).expect("creates");
    let committed = session
        .append(
            vec![
                user_message("a"),
                SessionEventData::TurnStart { turn: TurnId(1) },
            ],
            now_millis(),
        )
        .expect("commits");
    assert_eq!(
        committed.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![SessionSeq(0), SessionSeq(1)],
        "seqs are contiguous from zero"
    );
    assert_eq!(session.seq(), SessionSeq(2));
}

/// A sink failure after a previous success rolls back: seq and log do not
/// advance (a failed append changes neither log nor projection).
#[test]
fn persistence_failure_rolls_back_the_batch() {
    /// Fails the first EVENT append; the session header (the very first
    /// write in `create`) succeeds, matching a disk that dies mid-session.
    struct FailFirstEventAppend {
        inner: InMemorySink,
        header_written: std::sync::atomic::AtomicBool,
    }
    impl EventSink for FailFirstEventAppend {
        fn append_lines(
            &self,
            session: prax_contract::session::SessionId,
            lines: &[String],
        ) -> Result<(), SessionError> {
            let first_event = self
                .header_written
                .swap(true, std::sync::atomic::Ordering::SeqCst);
            if first_event {
                return Err(SessionError::Persistence {
                    detail: "disk full".to_owned(),
                });
            }
            self.inner
                .append_lines(prax_contract::session::SessionId(session.0), lines)
        }
        fn load_lines(
            &self,
            session: prax_contract::session::SessionId,
        ) -> Result<Vec<String>, SessionError> {
            self.inner.load_lines(session)
        }
    }

    let core = SessionCore::new(Arc::new(FailFirstEventAppend {
        inner: InMemorySink::new(),
        header_written: std::sync::atomic::AtomicBool::new(false),
    }));
    let session = core.create(None, now_millis()).expect("header writes");
    let error = session
        .append(vec![user_message("lost")], now_millis())
        .expect_err("sink refuses");
    assert!(
        matches!(error, SessionError::Persistence { .. }),
        "got {error:?}"
    );
    assert_eq!(session.seq(), SessionSeq(0), "log did not advance");
    assert!(
        session.events(None).is_empty(),
        "no partial projection either"
    );
}

/// DSH: reentrant append throws. The same-thread guard lives in the
/// publish path; here we assert the complement — a *different* thread may
/// append while a subscription is live (no false positive).
#[tokio::test]
async fn cross_thread_append_during_subscribe_is_allowed() {
    let core = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = core.create(None, now_millis()).expect("creates");
    let mut live = session.subscribe();
    session
        .append(vec![user_message("first")], now_millis())
        .expect("commits");
    let other = tokio::task::spawn_blocking({
        let session = session.clone();
        move || session.append(vec![user_message("second")], now_millis())
    });
    other
        .await
        .expect("task joins")
        .expect("other thread appends fine");
    assert_eq!(session.seq(), SessionSeq(2));
    assert!(live.try_recv().is_ok(), "live feed delivered");
}

/// Golden replay: reload through the wire format into a fresh core and
/// get the identical event list.
#[test]
fn reopen_replays_the_identical_log() {
    let sink = Arc::new(InMemorySink::new());
    let concrete = Arc::clone(&sink);
    let dyn_sink: Arc<dyn EventSink> = concrete;
    let core = SessionCore::new(dyn_sink);
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(
            vec![
                SessionEventData::TurnStart { turn: TurnId(1) },
                SessionEventData::StepStart {
                    turn: TurnId(1),
                    step: StepId(1),
                },
                user_message("hello"),
                SessionEventData::AssistantMessage {
                    turn: TurnId(1),
                    step: StepId(1),
                    attempt: AttemptId(1),
                    content: ContentBlocks::from(vec![ContentBlock::Text {
                        text: "hi back".to_owned(),
                    }]),
                    usage: None,
                    surface: prax_contract::session::AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::ToolResult {
                    turn: TurnId(1),
                    step: StepId(1),
                    call: ToolCallId("call_1".to_owned()),
                    outcome: ToolOutcome::NotStarted,
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                        source_event_seqs: vec![],
                    },
                },
            ],
            Timestamp(1_000),
        )
        .expect("commits");

    let reopened = SessionCore::new(sink);
    let handle = reopened.open(&session.id()).expect("replays");
    assert_eq!(
        handle.events(None),
        session.events(None),
        "wire round-trip must be lossless"
    );
    assert_eq!(handle.header(), session.header());
}

/// The projection shows messages only: lifecycle events and settled
/// non-visible attempts stay internal.
#[test]
fn projection_shows_only_messages() {
    let core = SessionCore::new(Arc::new(InMemorySink::new()));
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(
            vec![
                SessionEventData::TurnStart { turn: TurnId(1) },
                user_message("question"),
                SessionEventData::AssistantAttempt {
                    turn: TurnId(1),
                    step: StepId(1),
                    attempt: AttemptId(1),
                },
                SessionEventData::AssistantMessage {
                    turn: TurnId(1),
                    step: StepId(1),
                    attempt: AttemptId(2),
                    content: ContentBlocks::from(vec![ContentBlock::Text {
                        text: "answer".to_owned(),
                    }]),
                    usage: None,
                    surface: prax_contract::session::AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
            ],
            now_millis(),
        )
        .expect("commits");
    let projection = session.projection();
    assert_eq!(projection.messages.len(), 2, "user + assistant only");
    assert!(matches!(
        &projection.messages[0],
        RequestMessage::User { .. }
    ));
    assert!(matches!(
        &projection.messages[1],
        RequestMessage::Assistant { .. }
    ));
}

/// Unknown tags survive the wire (DSH `ignorable` refusal rule is the
/// reader's decision; the transport must not lose data).
#[test]
fn unknown_event_from_older_writer_survives() {
    let line = wire::to_line(&prax_contract::session::SessionEvent {
        seq: SessionSeq(9),
        time: Timestamp(1),
        data: SessionEventData::Unknown {
            tag: "plugin/new-feature".to_owned(),
            payload: serde_json::json!({ "x": 1 }),
            ignorable: true,
        },
    })
    .expect("serializes");
    let event = wire::from_line(&line).expect("reads back");
    assert!(matches!(
        event.data,
        SessionEventData::Unknown { ref tag, ignorable: true, .. } if tag == "plugin/new-feature"
    ));
}
