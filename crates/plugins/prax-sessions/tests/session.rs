//! Session behavior tests, mapped one-to-one to DSH `session` behaviors
//! (see PORTING.md for the mapping table).

use std::sync::Arc;

use prax_contract::llm::{ContentBlock, ContentBlocks, RequestMessage};
use prax_contract::session::SessionSeq;
use prax_contract::session::TurnId;
use prax_contract::session::{AttemptId, StepId};
use prax_contract::session::{
    CompactionId, DerivedSurface, SessionEventData, SessionId, SurfaceOp, Timestamp,
};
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

/// The replay contract: every committed variant maps to a stable wire tag
/// and replays as itself. A committed compaction marker must come back as
/// a `Compaction` event after reopen — degrading it to an ignorable
/// `Unknown` would fold the full pre-compaction history back into the
/// model view on every restart.
#[test]
fn compaction_marker_replays_as_compaction_after_reopen() {
    let sink = Arc::new(InMemorySink::new());
    let concrete = Arc::clone(&sink);
    let dyn_sink: Arc<dyn EventSink> = concrete;
    let seed = SessionCore::new(dyn_sink);
    let session = seed.create(None, now_millis()).expect("creates");
    session
        .append(vec![user_message("history to summarize")], Timestamp(1))
        .expect("seeds one event");
    session
        .append(
            vec![SessionEventData::Compaction {
                compaction: CompactionId(uuid::Uuid::new_v4()),
                through_seq: SessionSeq(0),
                summary: "everything before seq 0, summarized".to_owned(),
            }],
            Timestamp(2),
        )
        .expect("commits the compaction marker");

    let reopened = SessionCore::new(sink).open(&session.id()).expect("replays");
    let replayed = reopened.events(None);
    assert_eq!(replayed.len(), 2, "the event and the marker event");
    assert!(
        matches!(&replayed[1].data, SessionEventData::Compaction { .. }),
        "the marker must replay as Compaction, not degrade to an ignorable \
         Unknown: {:?}",
        replayed[1].data
    );
    assert_eq!(
        reopened.events(None),
        session.events(None),
        "the replay is lossless"
    );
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
            surface: None,
        },
    })
    .expect("serializes");
    let event = wire::from_line(&line).expect("reads back");
    assert!(matches!(
        event.data,
        SessionEventData::Unknown { ref tag, ignorable: true, .. } if tag == "plugin/new-feature"
    ));
}

/// A sink whose log lines are directly writable, so a test can splice
/// arbitrary (even contract-violating) lines into the log.
#[derive(Default)]
struct RawSink {
    lines: std::sync::Mutex<Vec<String>>,
}

impl RawSink {
    fn splice_last(&self, line: String) {
        *self
            .lines
            .lock()
            .expect("raw sink lock poisoned")
            .last_mut()
            .expect("a last line exists") = line;
    }

    fn seqs(&self) -> Vec<u64> {
        self.lines
            .lock()
            .expect("raw sink lock poisoned")
            .iter()
            .filter_map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()?
                    .get("seq")?
                    .as_u64()
            })
            .collect()
    }
}

impl EventSink for RawSink {
    fn append_lines(
        &self,
        _session: prax_contract::session::SessionId,
        lines: &[String],
    ) -> Result<(), SessionError> {
        self.lines
            .lock()
            .expect("raw sink lock poisoned")
            .extend_from_slice(lines);
        Ok(())
    }

    fn load_lines(
        &self,
        _session: prax_contract::session::SessionId,
    ) -> Result<Vec<String>, SessionError> {
        Ok(self.lines.lock().expect("raw sink lock poisoned").clone())
    }
}

/// A replayed log whose seqs are not contiguous from zero is corrupt:
/// open refuses it instead of building a handle whose next append would
/// reuse a live seq.
#[test]
fn replay_refuses_a_log_with_a_seq_gap() {
    let sink = Arc::new(RawSink::default());
    let concrete: Arc<RawSink> = Arc::clone(&sink);
    let sink_dyn: Arc<dyn EventSink> = concrete;
    let core = SessionCore::new(Arc::clone(&sink_dyn));
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(vec![user_message("kept")], Timestamp(1))
        .expect("commits");

    // A well-formed event line whose seq skips the next position.
    let gapped = wire::to_line(&prax_contract::session::SessionEvent {
        seq: SessionSeq(2),
        time: Timestamp(2),
        data: user_message("skipped a seq"),
    })
    .expect("serializes");
    sink.lines
        .lock()
        .expect("raw sink lock poisoned")
        .push(gapped);

    let error = SessionCore::new(Arc::clone(&sink_dyn))
        .open(&session.id())
        .expect_err("a seq gap refuses the replay");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("seq")),
        "got {error:?}"
    );

    // Control: the same line with the contiguous seq replays fine.
    sink.splice_last(
        wire::to_line(&prax_contract::session::SessionEvent {
            seq: SessionSeq(1),
            time: Timestamp(2),
            data: user_message("skipped a seq"),
        })
        .expect("serializes"),
    );
    let handle = SessionCore::new(Arc::clone(&sink_dyn))
        .open(&session.id())
        .expect("a contiguous log replays");
    assert_eq!(handle.seq(), SessionSeq(2), "both events replay");
    assert_eq!(
        sink.seqs(),
        vec![0, 1],
        "the committed log is exactly the two contiguous events"
    );
}

/// Two concurrent opens of one id must yield the same live handle: a
/// replay that finishes second must hand out the already-registered
/// handle, not overwrite it — two handles would race on one log with two
/// independent append locks and assign the same seqs twice.
#[test]
fn concurrent_opens_share_one_handle() {
    /// Holds both replays inside `load_lines` on a shared barrier, so
    /// they genuinely overlap and both reach the registry insert. Only
    /// the first two loads are gated — later loads (the appends below
    /// consult the durable log through the same method) pass freely.
    struct GateSink {
        inner: Arc<InMemorySink>,
        barrier: Arc<std::sync::Barrier>,
        gated_left: std::sync::atomic::AtomicUsize,
    }
    impl EventSink for GateSink {
        fn append_lines(
            &self,
            session: prax_contract::session::SessionId,
            lines: &[String],
        ) -> Result<(), SessionError> {
            self.inner.append_lines(session, lines)
        }
        fn load_lines(
            &self,
            session: prax_contract::session::SessionId,
        ) -> Result<Vec<String>, SessionError> {
            if self
                .gated_left
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok()
            {
                self.barrier.wait();
            }
            self.inner.load_lines(session)
        }
    }

    let inner = Arc::new(InMemorySink::new());
    let concrete: Arc<InMemorySink> = Arc::clone(&inner);
    let inner_dyn: Arc<dyn EventSink> = concrete;
    let seed = SessionCore::new(Arc::clone(&inner_dyn));
    let session = seed.create(None, now_millis()).expect("creates");

    let barrier = Arc::new(std::sync::Barrier::new(3));
    let gate = Arc::new(GateSink {
        inner: Arc::clone(&inner),
        barrier: Arc::clone(&barrier),
        gated_left: std::sync::atomic::AtomicUsize::new(2),
    });
    let core = Arc::new(SessionCore::new(gate));

    let opens: Vec<_> = (0..2)
        .map(|_| {
            let core = Arc::clone(&core);
            let id = session.id();
            std::thread::spawn(move || core.open(&id))
        })
        .collect();
    barrier.wait();
    let handles: Vec<_> = opens
        .into_iter()
        .map(|thread| thread.join().expect("open joins").expect("replays"))
        .collect();
    let (first, second) = (&handles[0], &handles[1]);

    first
        .append(vec![user_message("from first")], Timestamp(10))
        .expect("first handle appends");
    second
        .append(vec![user_message("from second")], Timestamp(11))
        .expect("second handle appends on the same log");

    assert_eq!(
        first.seq(),
        SessionSeq(2),
        "the first handle sees both appends"
    );
    assert_eq!(
        second.events(None).len(),
        2,
        "the second handle is the same live log, not a stale replay"
    );
    let lines = inner.load_lines(session.id()).expect("reads the log");
    assert_eq!(lines.len(), 3, "header + exactly two events landed");
    let seqs: Vec<u64> = lines
        .iter()
        .filter_map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()?
                .get("seq")?
                .as_u64()
        })
        .collect();
    assert_eq!(
        seqs,
        vec![0, 1],
        "one append lock gives contiguous seqs; two handles would assign seq 0 twice: {seqs:?}"
    );
}

/// RED-TEAM (Round 3): `create_with_id` checked the registry under one
/// lock scope and inserted under a much later one, with the durable
/// header append between them — two concurrent creates of one id both
/// passed the check and both committed a header: two live handles on one
/// log with independent append locks, and a replay-breaking double
/// header. The check, the durable create, and the insert now share one
/// lock scope, and the durable create itself is atomic-on-empty.
#[test]
fn concurrent_create_with_id_yields_one_handle() {
    /// Parks the FIRST caller inside `load_lines` — squarely in the old
    /// check-then-act window — until the test releases it, then returns
    /// the SNAPSHOT taken at park time, so the resumed create acts on
    /// stale knowledge exactly like a real interleaving.
    struct SnapshotGateSink {
        inner: InMemorySink,
        arm: std::sync::atomic::AtomicBool,
        parked: std::sync::atomic::AtomicBool,
        release: std::sync::Mutex<bool>,
        release_signal: std::sync::Condvar,
    }
    impl EventSink for SnapshotGateSink {
        fn append_lines(
            &self,
            session: prax_contract::session::SessionId,
            lines: &[String],
        ) -> Result<(), SessionError> {
            self.inner.append_lines(session, lines)
        }
        fn load_lines(
            &self,
            session: prax_contract::session::SessionId,
        ) -> Result<Vec<String>, SessionError> {
            let snapshot = self.inner.load_lines(session)?;
            if self.arm.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.parked.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut released = self.release.lock().expect("gate lock poisoned");
                while !*released {
                    released = self
                        .release_signal
                        .wait(released)
                        .expect("gate lock poisoned");
                }
            }
            Ok(snapshot)
        }
    }

    let gate = Arc::new(SnapshotGateSink {
        inner: InMemorySink::new(),
        arm: std::sync::atomic::AtomicBool::new(true),
        parked: std::sync::atomic::AtomicBool::new(false),
        release: std::sync::Mutex::new(false),
        release_signal: std::sync::Condvar::new(),
    });
    let gate_for_core = Arc::clone(&gate);
    let gate_dyn: Arc<dyn EventSink> = gate_for_core;
    let core = Arc::new(SessionCore::new(gate_dyn));
    let uuid = uuid::Uuid::new_v4();

    // First create: parks inside the durable-log check, before its
    // header append and registry insert.
    let first = {
        let core = Arc::clone(&core);
        let id = SessionId(uuid);
        std::thread::spawn(move || core.create_with_id(id, None, Timestamp(1)))
    };
    while !gate.parked.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::yield_now();
    }
    // Second create of the SAME id, started while the first is parked.
    let second = {
        let core = Arc::clone(&core);
        let id = SessionId(uuid);
        std::thread::spawn(move || core.create_with_id(id, None, Timestamp(2)))
    };
    // Free the first create only after the second has started.
    *gate.release.lock().expect("gate lock poisoned") = true;
    gate.release_signal.notify_all();

    let first = first.join().expect("first create joins");
    let second = second.join().expect("second create joins");
    let outcomes = [first, second];
    let wins = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    let refusals: Vec<String> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err().map(ToString::to_string))
        .collect();
    assert_eq!(
        wins, 1,
        "exactly one create of the id wins; refusals: {refusals:?}"
    );
    let lines = gate
        .inner
        .load_lines(SessionId(uuid))
        .expect("reads the durable log");
    assert_eq!(lines.len(), 1, "exactly one header line landed: {lines:?}");
}

/// RED-TEAM (Round 3): a handle replayed by a second core over the same
/// sink holds a stale snapshot once another handle appends — the old
/// append path wrote seqs the durable log already had, permanently
/// bricking replay (a duplicate seq fails the contiguity contract). The
/// sink now validates the caller's tail at write time and refuses.
#[test]
fn stale_handle_append_is_refused_not_duplicated() {
    let sink = Arc::new(InMemorySink::new());
    let concrete: Arc<InMemorySink> = Arc::clone(&sink);
    let dyn_sink: Arc<dyn EventSink> = concrete;
    let core_a = SessionCore::new(Arc::clone(&dyn_sink));
    // A second core over the SAME sink: its own registry, its own replay.
    let core_b = SessionCore::new(dyn_sink);
    let uuid = uuid::Uuid::new_v4();
    let live = core_a
        .create_with_id(SessionId(uuid), None, Timestamp(1))
        .expect("the first core creates");
    let stale = core_b
        .open(&SessionId(uuid))
        .expect("the second core replays");

    live.append(vec![user_message("committed elsewhere")], Timestamp(2))
        .expect("the live handle appends seq 0");
    let error = stale
        .append(vec![user_message("from the stale snapshot")], Timestamp(3))
        .expect_err("a stale-snapshot append must be refused, not duplicated");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("seq")),
        "the refusal names both seqs: {error:?}"
    );
    let lines = sink
        .load_lines(SessionId(uuid))
        .expect("reads the durable log");
    assert_eq!(
        lines.len(),
        2,
        "header + the one real event; no duplicated seq: {lines:?}"
    );
    live.append(
        vec![user_message("the live handle continues")],
        Timestamp(4),
    )
    .expect("the honest handle keeps working");
}

/// RED-TEAM (Round 3): the compactor snapshots `through_seq`, then awaits
/// the summary. A message committed inside that window has a higher seq
/// but predates the summary content — and committing the stale marker let
/// the projection fold destroy it (`messages.clear()`), silently dropping
/// a user turn from the model-visible surface. A marker whose cutoff does
/// not cut exactly at its own seq is now refused at commit time, inside
/// the append lock, so the race window cannot produce a committed lie.
#[test]
fn stale_compaction_marker_is_refused_not_committed() {
    let core = SessionCore::new(Arc::new(InMemorySink::new()));
    let session = core.create(None, now_millis()).expect("creates");
    let history: Vec<SessionEventData> = (0..9)
        .map(|index| user_message(&format!("history {index}")))
        .collect();
    session
        .append(history, Timestamp(1))
        .expect("seeds nine events (seqs 0..=8)");

    // The summarizer snapshot said "through seq 8"; a commit lands while
    // the summary is awaited.
    session
        .append(
            vec![user_message("committed while the summarizer awaited")],
            Timestamp(2),
        )
        .expect("the concurrent commit takes seq 9");

    let error = session
        .append(
            vec![SessionEventData::Compaction {
                compaction: CompactionId(uuid::Uuid::new_v4()),
                through_seq: SessionSeq(8),
                summary: "summary of the stale snapshot".to_owned(),
            }],
            Timestamp(3),
        )
        .expect_err("a stale cutoff must be refused, never silently drop the late event");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("seq")),
        "the refusal names the seqs: {error:?}"
    );
    assert_eq!(
        session.seq(),
        SessionSeq(10),
        "the refusal left the log unchanged"
    );

    // The honest retry — re-snapshot and cut at the live tail — commits.
    session
        .append(
            vec![SessionEventData::Compaction {
                compaction: CompactionId(uuid::Uuid::new_v4()),
                through_seq: SessionSeq(9),
                summary: "summary of the fresh snapshot".to_owned(),
            }],
            Timestamp(4),
        )
        .expect("a marker cut at the live tail commits");
    assert_eq!(session.seq(), SessionSeq(11));
}
