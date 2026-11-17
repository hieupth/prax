//! JSONL backend behavior tests (restart durability, torn tail, mid-log
//! corruption, cross-process lease).

use std::sync::Arc;

use prax_contract::session::{SessionEventData, Timestamp};
use prax_contract::session::{SessionId, SessionSeq, TurnId};
use prax_sessions::core::{EventSink, SessionCore, SessionError, now_millis};
use std::io::Write;

use prax_sessions::jsonl::{JsonlError, JsonlSink};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-jsonl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn sink(dir: &std::path::Path) -> Arc<JsonlSink> {
    Arc::new(JsonlSink::open(dir).expect("opens"))
}

fn as_dyn(sink: Arc<JsonlSink>) -> Arc<dyn EventSink> {
    sink
}

#[test]
fn sessions_survive_a_full_restart() {
    let dir = temp_dir("restart");
    let store = sink(&dir);
    let core = SessionCore::new(as_dyn(Arc::clone(&store)));
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(
            vec![
                SessionEventData::TurnStart { turn: TurnId(1) },
                SessionEventData::TurnEnd {
                    turn: TurnId(1),
                    reason: prax_contract::session::TurnEndReason::Completed,
                },
            ],
            Timestamp(5),
        )
        .expect("commits and fsyncs");

    let restarted = SessionCore::new(as_dyn(Arc::clone(&store)));
    let handle = restarted.open(&session.id()).expect("replays");
    assert_eq!(handle.seq(), SessionSeq(2));
    assert_eq!(handle.events(None).len(), 2);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn torn_tail_is_truncated_and_recovered() {
    let dir = temp_dir("torn");
    let store = sink(&dir);
    let core = SessionCore::new(as_dyn(Arc::clone(&store)));
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(
            vec![SessionEventData::TurnStart { turn: TurnId(1) }],
            Timestamp(1),
        )
        .expect("commits");

    // Simulate a crash mid-write: append garbage without a newline.
    let log_path = dir.join(format!("{}.jsonl", session.id().0));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .expect("opens log");
    file.write_all(br#"{"seq":1,"time":2,"event":"turn/e"#)
        .expect("writes torn line");

    let reloaded = store.load_lines(session.id()).expect("recovers");
    // Header line + the one complete event; the torn fragment is gone and
    // a second reload is stable (the file ends newline-terminated now).
    assert_eq!(
        reloaded.len(),
        2,
        "header + one complete event remain: {reloaded:?}"
    );
    assert!(
        reloaded.iter().any(|line| line.contains("turn/start")),
        "the complete event is kept: {reloaded:?}"
    );
    assert_eq!(
        store.load_lines(session.id()).expect("second reload"),
        reloaded,
        "recovery is stable"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mid_log_corruption_is_a_hard_stop() {
    let dir = temp_dir("corrupt");
    let store = sink(&dir);
    let core = SessionCore::new(as_dyn(Arc::clone(&store)));
    let session = core.create(None, now_millis()).expect("creates");
    session
        .append(
            vec![SessionEventData::TurnStart { turn: TurnId(1) }],
            Timestamp(1),
        )
        .expect("commits");

    let log_path = dir.join(format!("{}.jsonl", session.id().0));
    let text = std::fs::read_to_string(&log_path).expect("reads");
    let mut lines: Vec<&str> = text.lines().collect();
    // Splice a broken but newline-terminated line into the middle.
    lines.insert(1, "{not json at all}");
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(&log_path, text).expect("writes");

    let error = store.load_lines(session.id()).expect_err("must refuse");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("corrupt")),
        "got {error:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn live_foreign_lease_is_refused_and_stale_is_taken_over() {
    let dir = temp_dir("lease");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());

    // A lock owned by a live foreign process (pid 1 always exists here).
    let lock_path = dir.join(format!("{}.jsonl.lock", session_id.0));
    std::fs::write(&lock_path, "1\n").expect("writes lock");
    let error = store
        .load_lines(SessionId(session_id.0))
        .and_then(|lines| {
            store
                .append_lines(SessionId(session_id.0), &["{}".to_owned()])
                .map(|()| lines)
        })
        .expect_err("live foreign pid refuses");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("locked")),
        "got {error:?}"
    );

    // A lock owned by a dead pid is stale: taken over silently.
    std::fs::write(&lock_path, "999999999\n").expect("writes stale lock");
    store
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect("stale lock taken over");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lease_error_type_is_public_and_descriptive() {
    let error = JsonlError::LeaseHeld {
        session: SessionId(uuid::Uuid::new_v4()),
        pid: 42,
    };
    assert!(error.to_string().contains("pid 42"));
}
