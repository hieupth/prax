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

/// A blank line is corruption too — the writer never emits one — so it
/// must hard-stop, never be silently skipped like the trailing empty
/// fragment after the final newline.
#[test]
fn blank_line_mid_log_is_a_hard_stop() {
    let dir = temp_dir("blank");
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
    lines.insert(1, "");
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(&log_path, text).expect("writes");

    let error = store
        .load_lines(session.id())
        .expect_err("blank line refuses the load");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("corrupt")),
        "got {error:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A torn tail holding partial UTF-8 bytes (a crash in the middle of a
/// multi-byte character) recovers like any torn tail — read as bytes, the
/// tail is discarded — instead of failing the whole load.
#[test]
fn torn_tail_with_invalid_utf8_is_truncated_not_fatal() {
    let dir = temp_dir("torn-utf8");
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
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .expect("opens log");
    // Partial multi-byte character, no trailing newline.
    file.write_all(b"\xf0\x9f\x92").expect("writes torn tail");

    let reloaded = store
        .load_lines(session.id())
        .expect("recovers despite the invalid UTF-8 tail");
    assert_eq!(
        reloaded.len(),
        2,
        "header + the one complete event remain: {reloaded:?}"
    );
    assert_eq!(
        store.load_lines(session.id()).expect("second reload"),
        reloaded,
        "recovery is stable"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The torn tail of a writer whose lease we do NOT hold stays on disk: it
/// is excluded from the read, but never truncated under a live foreign
/// writer.
#[test]
fn torn_tail_of_a_live_foreign_writer_is_kept_on_disk() {
    let dir = temp_dir("torn-foreign");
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
    let torn = b"{\"seq\":1,\"torn";
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .expect("opens log");
        file.write_all(torn).expect("writes torn tail");
    }
    // A second sink instance in this process sees a lock held by a live
    // foreign process (pid 1 always exists here).
    std::fs::write(dir.join(format!("{}.jsonl.lock", session.id().0)), "1\n")
        .expect("writes foreign lock");
    let foreign = JsonlSink::open(&dir).expect("second sink");

    let reloaded = foreign
        .load_lines(session.id())
        .expect("loads without the lease");
    assert_eq!(
        reloaded.len(),
        2,
        "header + the complete event, tail excluded: {reloaded:?}"
    );
    let bytes = std::fs::read(&log_path).expect("reads log bytes");
    assert!(
        bytes.ends_with(torn),
        "the foreign writer's tail stays on disk: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn live_foreign_lease_is_refused_and_release_frees_it() {
    let dir = temp_dir("lease");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());
    let lock_path = dir.join(format!("{}.jsonl.lock", session_id.0));

    // A LIVE foreign holder: a real advisory flock on the lock file — the
    // same primitive the sink uses, held the way another process would
    // hold it. There is no pid-file stale detection anymore: the kernel
    // owns the lease, so the ONLY refusal is an actual held lock.
    let foreign = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&lock_path)
        .expect("opens the lock file");
    let foreign_lock =
        nix::fcntl::Flock::lock(foreign, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .expect("the foreign holder takes the flock first");

    let error = store
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect_err("a live foreign holder refuses");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("locked")),
        "got {error:?}"
    );

    // Release (a dead holder needs no takeover: the kernel frees the
    // flock on exit/drop) and the sink acquires atomically.
    drop(foreign_lock);
    store
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect("released lease is acquirable");
    std::fs::remove_dir_all(&dir).ok();
}

/// RED-TEAM: the old pid-file lease trusted our own pid — a second sink
/// INSTANCE in the same process silently bypassed the holder check and
/// appended concurrently to a log another instance held. flock conflicts
/// per open file description, so two sinks in ONE process exclude each
/// other too.
#[test]
fn a_second_sink_in_the_same_process_is_refused() {
    let dir = temp_dir("lease-same-process");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());
    store
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect("the first sink holds the lease");
    let second = sink(&dir);
    let error = second
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect_err("the same-process second sink is refused");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("locked")),
        "got {error:?}"
    );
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
