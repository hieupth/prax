//! JSONL backend behavior tests (restart durability, torn tail, mid-log
//! corruption, cross-process lease).

use std::sync::Arc;

use prax_contract::session::{SessionEventData, Timestamp};
use prax_contract::session::{SessionId, SessionSeq, TurnId};
use prax_sessions::core::{EventSink, SessionCore, SessionError, now_millis};
use std::io::Write;

use prax_sessions::jsonl::{JsonlError, JsonlSink};
use std::os::unix::fs::PermissionsExt;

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

/// RED-TEAM (Round 2): the lock file used to be opened with plain
/// `OpenOptions`, which follows symlinks — a planted symlink at the lock
/// path pointed the whole write lease (and its pid write) at an arbitrary
/// victim file, and let two holders bypass the lease through different
/// resolved files. The lease must refuse a symlinked lock path outright,
/// leave the symlink target untouched, and name the refusal.
#[test]
fn planted_symlink_lock_path_is_refused_not_followed() {
    let dir = temp_dir("symlink-lock");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());
    let victim = dir.join("victim.txt");
    let victim_bytes = b"precious bytes\n";
    std::fs::write(&victim, victim_bytes).expect("writes the victim file");
    std::os::unix::fs::symlink(&victim, dir.join(format!("{}.jsonl.lock", session_id.0)))
        .expect("plants the symlink at the lock path");

    let error = store
        .append_lines(SessionId(session_id.0), &["{}".to_owned()])
        .expect_err("a symlinked lock path must be refused, not followed");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("symlink")),
        "the error must name the refusal: {error:?}"
    );
    assert_eq!(
        std::fs::read(&victim).expect("reads the victim back"),
        &victim_bytes[..],
        "the symlink target must be untouched"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Append one complete, fsync'd line to the log from a thread that holds
/// no lease, starting the moment the lease's pid diagnostic lands in the
/// lock file — that write happens inside the load's read-to-truncate
/// window, so the append deterministically races it. The log fd is opened
/// up front so the append itself is a single write once the trigger fires.
fn append_when_lease_pid_appears(
    log_path: &std::path::Path,
    lock_path: &std::path::Path,
    line: &'static [u8],
) -> std::thread::JoinHandle<()> {
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(log_path)
        .expect("appender opens the log");
    let lock_path = lock_path.to_path_buf();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let pid = std::fs::read_to_string(&lock_path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if pid == Some(std::process::id()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the lease never published its pid; the race trigger never fired"
            );
            std::thread::yield_now();
        }
        log.write_all(line).expect("appender writes its line");
        log.sync_all().expect("appender fsyncs its line");
    })
}

/// RED-TEAM (Round 2): `load_lines` used to read the log BEFORE taking the
/// lease, then truncate to that stale snapshot's complete-prefix length
/// once the lease was held — a writer whose fsync'd line landed between
/// the read and the truncate lost it. The truncation point must come from
/// bytes read under the lease and revalidated against the file's current
/// size; the appended line must survive every round.
///
/// The log is seeded with ~16 MB of complete lines so the load's read
/// spans milliseconds: the appended line then lands (via the pid trigger
/// fired inside the lease) far ahead of the fixed code's truncate, on any
/// scheduler — while the old code truncated to its pre-lease snapshot
/// length the moment the trigger fired.
#[test]
fn concurrent_append_is_never_truncated_by_load_lines() {
    for round in 0..3 {
        let dir = temp_dir("append-vs-truncate");
        let session_id = SessionId(uuid::Uuid::new_v4());
        let log_path = dir.join(format!("{}.jsonl", session_id.0));
        let lock_path = dir.join(format!("{}.jsonl.lock", session_id.0));
        // A committed prefix plus a torn tail, written before any sink
        // touches the session: the torn tail is what makes a lease-holding
        // load recover by truncating.
        let mut seed = String::with_capacity(16 << 20);
        let pad = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(8160));
        for _ in 0..2048 {
            seed.push_str(&pad);
        }
        seed.push_str("{\"seed\":1}\n\"torn");
        std::fs::create_dir_all(&dir).expect("creates the data dir");
        std::fs::write(&log_path, seed.as_bytes()).expect("seeds the log");
        let appender = append_when_lease_pid_appears(&log_path, &lock_path, b"{\"late\":42}\n");

        let store = sink(&dir);
        // The load may hard-stop on the spliced layout (torn tail glued
        // to the appended line) — that parse verdict is out of scope
        // here; the contract under test is that the appended line's
        // bytes survive on disk.
        let _ = store.load_lines(session_id);
        appender
            .join()
            .expect("the racing appender thread must complete");
        let disk = std::fs::read(&log_path).expect("reads the log back");
        assert!(
            disk.windows(b"{\"late\":42}\n".len())
                .any(|window| window == b"{\"late\":42}\n"),
            "round {round}: the concurrent writer's fsync'd line was truncated away \
             (disk holds {} bytes, ends with: {:?})",
            disk.len(),
            String::from_utf8_lossy(&disk[disk.len().saturating_sub(120)..]),
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// RED-TEAM (Round 3): a handle whose in-memory seq is behind the durable
/// log (here: a second core's independent replay over the same store)
/// used to append seqs the file already has — a duplicate seq fails the
/// contiguity contract on every later replay, bricking the log. The sink
/// now validates the caller's tail at write time, under the lease.
#[test]
fn stale_handle_append_is_refused_not_duplicated() {
    let dir = temp_dir("stale-append");
    let store = sink(&dir);
    let core_a = SessionCore::new(as_dyn(Arc::clone(&store)));
    let core_b = SessionCore::new(as_dyn(Arc::clone(&store)));
    let uuid = uuid::Uuid::new_v4();
    let live = core_a
        .create_with_id(SessionId(uuid), None, now_millis())
        .expect("the first core creates");
    let stale = core_b
        .open(&SessionId(uuid))
        .expect("the second core replays");

    live.append(
        vec![SessionEventData::TurnStart { turn: TurnId(1) }],
        Timestamp(2),
    )
    .expect("the live handle appends seq 0");
    let error = stale
        .append(
            vec![SessionEventData::TurnStart { turn: TurnId(2) }],
            Timestamp(3),
        )
        .expect_err("a stale-snapshot append must be refused, not duplicated");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("seq")),
        "the refusal names both seqs: {error:?}"
    );
    let lines = store
        .load_lines(SessionId(uuid))
        .expect("reads the log back");
    assert_eq!(
        lines.len(),
        2,
        "header + the one real event; no duplicated seq: {lines:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// LEDGER (Round 3): an append after an un-recovered torn tail glued
/// [torn][line] into one non-JSON line — a log bricked forever. The
/// append path now truncates a non-newline-terminated tail first, under
/// the held lease, instead of writing after it.
#[test]
fn append_after_a_torn_tail_truncates_it_instead_of_gluing() {
    let dir = temp_dir("append-torn");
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
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .expect("opens log");
        file.write_all(br#"{"seq":1,"torn"#)
            .expect("writes a torn tail, as a crash mid-write would");
    }
    store
        .append_lines(session.id(), &[r#"{"seq":2,"event":"ok"}"#.to_owned()])
        .expect("an append repairs the torn tail and lands");

    let lines = store
        .load_lines(session.id())
        .expect("the log is not bricked by a glued line");
    assert_eq!(
        lines.len(),
        3,
        "header + event + the new line, torn tail gone: {lines:?}"
    );
    assert!(
        lines
            .last()
            .expect("a last line exists")
            .contains("\"seq\":2"),
        "the new line is intact: {lines:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// RED-TEAM (Round 3, three duplicate findings): the log path was opened
/// WITHOUT `O_NOFOLLOW` — a planted `<id>.jsonl` symlink redirected
/// appends and torn-tail truncation at an arbitrary victim file. Same
/// discipline as the Round-2 lock-path fix: refuse, never follow.
#[test]
fn planted_symlink_log_path_is_refused_not_followed() {
    let dir = temp_dir("symlink-log");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());
    let victim = dir.join("victim.txt");
    let victim_bytes = b"precious bytes\n";
    std::fs::write(&victim, victim_bytes).expect("writes the victim file");
    std::os::unix::fs::symlink(&victim, dir.join(format!("{}.jsonl", session_id.0)))
        .expect("plants the symlink at the log path");

    let error = store
        .append_lines(session_id, &["{}".to_owned()])
        .expect_err("a symlinked log path must be refused, not followed");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("symlink")),
        "the error must name the refusal: {error:?}"
    );
    assert_eq!(
        std::fs::read(&victim).expect("reads the victim back"),
        &victim_bytes[..],
        "the symlink target must be untouched"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Round 3: transcripts were created without a mode under the default
/// data dir — world-readable session logs. New log files are 0600 and
/// the data directory 0700.
#[test]
fn transcripts_and_their_directory_are_owner_only() {
    // Pin the umask so the assertion tests our mode, not the environment's.
    let previous = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
    let dir = temp_dir("modes");
    let store = sink(&dir);
    let uuid = uuid::Uuid::new_v4();
    store
        .append_lines(SessionId(uuid), &["{}".to_owned()])
        .expect("creates the log");
    let mode = |path: &std::path::Path| {
        std::fs::metadata(path)
            .expect("stats the path")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(
        mode(&dir.join(format!("{uuid}.jsonl"))),
        0o600,
        "the transcript is owner-only"
    );
    assert_eq!(
        mode(&dir.join(format!("{uuid}.jsonl.lock"))),
        0o600,
        "the lease file is owner-only"
    );
    assert_eq!(mode(&dir), 0o700, "the data directory is owner-only");
    nix::sys::stat::umask(previous);
    std::fs::remove_dir_all(&dir).ok();
}

/// Round 3: the corrupt-line error sliced the bad line at byte 80 — a cut
/// landing mid-character panicked the error path itself. The cut now
/// floors to a char boundary.
#[test]
fn corrupt_line_error_survives_multibyte_at_the_cut() {
    let dir = temp_dir("corrupt-multibyte");
    let store = sink(&dir);
    let session_id = SessionId(uuid::Uuid::new_v4());
    // 79 ASCII bytes, then a 2-byte character straddling byte 80, then
    // more — the old `[..80]` cut lands mid-character and panics.
    let bad_line = format!("{}é{}", "a".repeat(79), "b".repeat(40));
    let log_path = dir.join(format!("{}.jsonl", session_id.0));
    std::fs::write(&log_path, format!("{bad_line}\n")).expect("writes the corrupt log");

    let error = store
        .load_lines(session_id)
        .expect_err("the corrupt line is refused");
    assert!(
        matches!(error, SessionError::Persistence { ref detail } if detail.contains("corrupt")),
        "got {error:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
