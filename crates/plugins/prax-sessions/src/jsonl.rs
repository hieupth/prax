//! The JSONL sink: one append-only file per session, fsync'd per batch.
//!
//! Durability rules (ported intent from DSH
//! `packages/session/session-persistence-jsonl`):
//!
//! - **cross-process write lease**: a `<id>.jsonl.lock` file, opened with
//!   `O_NOFOLLOW` (a symlink planted at the lock path is refused, never
//!   followed) and held by an exclusive flock, keeps a second server
//!   process out; the kernel releases the flock when the holder dies;
//! - **batch-atomic append**: a batch goes out as one buffer and is
//!   fsync'd before the session commits it in memory; on a write failure
//!   the file is truncated back to its pre-batch length, so a refused
//!   batch never leaves partial bytes that would corrupt the log's middle;
//! - **torn tail recovery**: a crash mid-write leaves a last line without
//!   its newline (possibly with partial UTF-8 bytes); on load the file is
//!   read as bytes, the tail after the final newline is discarded, and —
//!   when the write lease is held — truncated away, with the truncation
//!   point taken from bytes read under the lease (never from a pre-lease
//!   snapshot, which could destroy lines a writer fsync'd in the
//!   meantime). Corruption in the middle of the log (a broken line that
//!   *was* newline-terminated) is a hard stop, never silently skipped.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::core::{EventSink, SessionError};
use prax_contract::session::SessionId;

/// Failure of the JSONL backend.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JsonlError {
    /// Another live process owns this session's write lease.
    #[error("session log {} is locked by pid {pid}", session.0)]
    LeaseHeld {
        /// The session whose log is locked.
        session: SessionId,
        /// The live process holding the lease.
        pid: u32,
    },
    /// The lock path holds a symlink. The lease refuses to follow it:
    /// following one would point the write lease — and every append and
    /// truncation it performs — at an arbitrary, attacker-chosen file.
    #[error(
        "refusing symlinked lock file {}: the write lease must live on a real file, not a symlink",
        path.display()
    )]
    SymlinkedLock {
        /// The lock path that was refused because it is a symlink.
        path: PathBuf,
    },
    /// An I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// One JSONL-backed sink for many sessions under one data directory.
pub struct JsonlSink {
    dir: PathBuf,
    leases: Mutex<BTreeMap<String, (File, nix::fcntl::Flock<File>)>>,
}

impl std::fmt::Debug for JsonlSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlSink")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl JsonlSink {
    /// Store sessions as JSONL files under `dir` (created if missing).
    ///
    /// # Errors
    ///
    /// Returns [`JsonlError::Io`] when the directory cannot be created.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, JsonlError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            leases: Mutex::new(BTreeMap::new()),
        })
    }

    fn log_path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(format!("{}.jsonl", session.0))
    }

    fn lock_path(&self, session: &SessionId) -> PathBuf {
        PathBuf::from(format!("{}.lock", self.log_path(session).display()))
    }

    /// Acquire the cross-process lease for one session's log, or reuse the
    /// already-held one.
    ///
    /// The lease is an OS advisory lock (`flock`, exclusive, nonblocking):
    /// the kernel releases it when the holder dies, so there is no stale
    /// detection and no takeover window — either the flock wins RIGHT NOW,
    /// or a live holder exists. The previous pid-file check-then-act let
    /// two live processes both seize a dead pid's lease and splice
    /// concurrent, colliding appends into one log (Round-1 confirmed,
    /// repro-probed), and a same-process second sink silently bypassed it
    /// because the holder check trusted our own pid. Both are structurally
    /// gone: flock conflicts per open-file-description, even within one
    /// process.
    fn lease(&self, session: &SessionId) -> Result<File, JsonlError> {
        let key = session.0.to_string();
        let session_value = session.0;
        if let Some((file, _lock)) = self
            .leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .get(&key)
        {
            return file.try_clone().map_err(JsonlError::Io);
        }
        let lock_path = self.lock_path(&SessionId(session_value));
        // O_NOFOLLOW is load-bearing: opened with plain flags, a symlink
        // planted at the lock path would point the whole lease — and the
        // log appends/truncations it guards — at an arbitrary file, and
        // two holders could bypass the lease through different resolved
        // files (Round-2 confirmed). With O_NOFOLLOW the kernel refuses
        // the open (ELOOP) instead, so the flock applies to the real,
        // un-symlinkable file. (Same syscall the nix open would issue,
        // through std's safe wrapper.)
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&lock_path);
        let lock = match lock {
            Ok(lock) => lock,
            Err(error)
                if error.raw_os_error().map(nix::errno::Errno::from_raw)
                    == Some(nix::errno::Errno::ELOOP) =>
            {
                return Err(JsonlError::SymlinkedLock { path: lock_path });
            }
            Err(error) => return Err(JsonlError::Io(error)),
        };
        let mut lock =
            match nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock) {
                Ok(lock) => lock,
                Err((_, nix::errno::Errno::EWOULDBLOCK)) => {
                    // A LIVE holder exists (kernel-held lock). The pid in the
                    // file is best-effort diagnostics only.
                    let pid = std::fs::read_to_string(&lock_path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u32>().ok())
                        .unwrap_or(0);
                    return Err(JsonlError::LeaseHeld {
                        session: SessionId(session_value),
                        pid,
                    });
                }
                Err((_, error)) => return Err(JsonlError::Io(std::io::Error::from(error))),
            };
        // Best-effort diagnostics for a live holder's error message; the
        // lock itself is the ownership proof, not this content. Written
        // through the held descriptor — never re-opened by path, which
        // would follow a lock file swapped in after the O_NOFOLLOW open.
        let _ = lock.set_len(0);
        let _ = lock.write_all(std::process::id().to_string().as_bytes());
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(self.log_path(&SessionId(session_value)))?;
        let mut leases = self.leases.lock().expect("jsonl lease lock poisoned");
        leases.insert(key, (log.try_clone()?, lock));
        Ok(log)
    }
}

/// The append surface of one open log file. A private seam over [`File`]
/// so the batch-atomic write/rollback behavior is testable with a
/// fault-injecting file.
trait LogFile {
    /// The current byte length of the file.
    fn size(&self) -> std::io::Result<u64>;
    /// Append `bytes` at the end of the file (the log is opened in append
    /// mode, so the write always lands at the end).
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    /// Truncate the file back to `len` bytes and make that durable.
    fn roll_back_to(&mut self, len: u64) -> std::io::Result<()>;
    /// Flush the file to durable storage.
    fn durable_sync(&mut self) -> std::io::Result<()>;
}

impl LogFile for File {
    fn size(&self) -> std::io::Result<u64> {
        self.metadata().map(|metadata| metadata.len())
    }

    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_all(bytes)
    }

    fn roll_back_to(&mut self, len: u64) -> std::io::Result<()> {
        self.set_len(len).and_then(|()| self.sync_all())
    }

    fn durable_sync(&mut self) -> std::io::Result<()> {
        self.sync_all()
    }
}

/// Write one batch durably: the whole batch goes out as a single buffer
/// and is fsync'd before the caller commits it in memory. On any failure
/// the file is truncated back to its pre-batch length — a refused batch
/// must leave no partial bytes behind, or the next append would splice a
/// torn line into the middle of the log (a permanent hard stop on load).
fn append_batch(log: &mut dyn LogFile, lines: &[String]) -> Result<(), SessionError> {
    let start = log.size().map_err(|error| io_failure(&error))?;
    let mut batch = Vec::new();
    for line in lines {
        batch.extend_from_slice(line.as_bytes());
        batch.push(b'\n');
    }
    match log.append(&batch).and_then(|()| log.durable_sync()) {
        Ok(()) => Ok(()),
        Err(error) => {
            let rolled_back = log.roll_back_to(start);
            Err(match rolled_back {
                Ok(()) => io_failure(&error),
                Err(rollback) => SessionError::Persistence {
                    detail: format!(
                        "append failed ({error}); rollback to {start} bytes also failed: {rollback}"
                    ),
                },
            })
        }
    }
}

impl EventSink for JsonlSink {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let mut log = self
            .lease(&session)
            .map_err(|error| jsonl_failure(&error))?;
        append_batch(&mut log, lines)
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        // The lease is decided FIRST and the bytes are read under it: the
        // truncation point must come from a read made while the lease is
        // held, never from a pre-lease snapshot — a writer whose fsync'd
        // line lands between a stale read and the truncate would lose it
        // (Round-2 confirmed).
        let lease = match self.lease(&session) {
            Ok(_) => LeaseHold::Held,
            Err(JsonlError::LeaseHeld { .. }) => LeaseHold::Foreign,
            Err(error) => return Err(jsonl_failure(&error)),
        };
        let path = self.log_path(&session);
        let bytes = read_back_torn_tail(&path, lease).map_err(|error| io_failure(&error))?;
        let complete_len = complete_prefix_len(&bytes);
        // The complete prefix must be valid UTF-8: bad bytes inside it are
        // mid-log corruption, a hard stop, never a silent skip.
        let complete = std::str::from_utf8(&bytes[..complete_len]).map_err(|error| {
            SessionError::Persistence {
                detail: format!("corrupt log (invalid UTF-8 in complete lines): {error}"),
            }
        })?;
        let lines: Vec<String> = complete.lines().map(str::to_owned).collect();
        // A complete line that is not valid JSON (an empty one included —
        // the writer never emits one) is mid-log corruption — a hard stop,
        // never a silent skip.
        if let Some(bad) = lines.iter().find(|line| !line_is_json(line)) {
            return Err(SessionError::Persistence {
                detail: format!("corrupt log line (not JSON): {}", &bad[..bad.len().min(80)]),
            });
        }
        Ok(lines)
    }
}

/// The byte length of the newline-terminated prefix of `bytes`. Our writer
/// only ever writes newline-terminated lines, so bytes after the final
/// newline are a torn tail from a crash mid-write; read BYTES, not text —
/// the tail may hold partial UTF-8 that must not fail the read.
fn complete_prefix_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1)
}

/// How often a torn-tail recovery revalidates its snapshot before
/// refusing: only a writer ignoring the lease we hold could keep growing
/// the file, and that is corruption just as a broken middle line is.
const TAIL_RECOVERY_RETRIES: usize = 8;

/// Whether this sink holds the session's write lease during a load: only
/// a lease-holding load may truncate a torn tail away.
#[derive(Clone, Copy)]
enum LeaseHold {
    /// Our sink holds the lease; torn-tail truncation is allowed.
    Held,
    /// A live foreign process holds it; never truncate.
    Foreign,
}

/// Read the log and truncate a torn tail away when the [`LeaseHold`] is
/// ours.
///
/// Without the lease the tail is excluded from the returned bytes but
/// never truncated: it may belong to a live writer in another process.
///
/// With the lease, the truncation point comes from the bytes just read,
/// and the truncate only fires when the file is still exactly those
/// bytes' length — growth between the read and the truncate invalidates
/// the snapshot (it may hold a writer's fsync'd lines), so the read is
/// redone. Truncating a stale length would destroy those lines.
fn read_back_torn_tail(path: &Path, lease: LeaseHold) -> std::io::Result<Vec<u8>> {
    for _ in 0..TAIL_RECOVERY_RETRIES {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let complete_len = complete_prefix_len(&bytes);
        let may_truncate = match lease {
            LeaseHold::Held => true,
            LeaseHold::Foreign => false,
        };
        if !may_truncate || complete_len == bytes.len() {
            return Ok(bytes); // nothing to truncate — or not ours to truncate
        }
        let unchanged =
            std::fs::metadata(path)?.len() == u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if !unchanged {
            continue; // grew (or shrank) under us: stale snapshot, re-read
        }
        truncate_to(path, complete_len)?;
        return Ok(bytes);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "log kept growing while recovering its torn tail; truncation refused",
    ))
}

fn truncate_to(path: &Path, keep: usize) -> std::io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(u64::try_from(keep).expect("prefix length fits u64"))?;
    file.sync_all()
}

fn line_is_json(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok()
}

fn jsonl_failure(error: &JsonlError) -> SessionError {
    SessionError::Persistence {
        detail: error.to_string(),
    }
}

fn io_failure(error: &std::io::Error) -> SessionError {
    SessionError::Persistence {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{LogFile, append_batch};
    use crate::core::SessionError;

    /// An in-memory log file that can simulate a disk filling up mid-batch
    /// and records what the batch writer did to it.
    #[derive(Default)]
    struct FakeLog {
        bytes: Vec<u8>,
        write_calls: usize,
        syncs: usize,
        /// When set: bytes beyond this length hit a full disk — the write
        /// lands its partial prefix, then fails.
        capacity: Option<usize>,
        rolled_back_to: Vec<u64>,
    }

    impl FakeLog {
        fn full(bytes: &[u8], capacity: usize) -> Self {
            Self {
                bytes: bytes.to_vec(),
                capacity: Some(capacity),
                ..FakeLog::default()
            }
        }
    }

    impl LogFile for FakeLog {
        fn size(&self) -> io::Result<u64> {
            Ok(u64::try_from(self.bytes.len()).unwrap_or(u64::MAX))
        }

        fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.write_calls += 1;
            match self.capacity {
                Some(capacity) if self.bytes.len() + bytes.len() > capacity => {
                    let room = capacity.saturating_sub(self.bytes.len());
                    self.bytes.extend_from_slice(&bytes[..room]);
                    Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "no space left on device",
                    ))
                }
                _ => {
                    self.bytes.extend_from_slice(bytes);
                    Ok(())
                }
            }
        }

        fn roll_back_to(&mut self, len: u64) -> io::Result<()> {
            self.rolled_back_to.push(len);
            self.bytes
                .truncate(usize::try_from(len).unwrap_or(usize::MAX));
            Ok(())
        }

        fn durable_sync(&mut self) -> io::Result<()> {
            self.syncs += 1;
            Ok(())
        }
    }

    #[test]
    fn append_batch_writes_the_whole_batch_as_one_buffer() {
        let mut log = FakeLog {
            bytes: b"header\n".to_vec(),
            ..FakeLog::default()
        };
        append_batch(&mut log, &["first".to_owned(), "second".to_owned()])
            .expect("a batch that fits lands whole");
        assert_eq!(log.write_calls, 1, "one write per batch, not one per line");
        assert_eq!(
            log.bytes, b"header\nfirst\nsecond\n",
            "every line lands, newline-terminated"
        );
        assert_eq!(log.syncs, 1, "one fsync per batch");
        assert!(
            log.rolled_back_to.is_empty(),
            "a successful batch never rolls back"
        );
    }

    #[test]
    fn append_batch_rolls_back_to_the_pre_batch_length_on_failure() {
        // 9 bytes of capacity behind a 7-byte prefix: the batch cannot fit.
        let mut log = FakeLog::full(b"header\n", 9);
        let error = append_batch(&mut log, &["first".to_owned(), "second".to_owned()])
            .expect_err("a full disk refuses the batch");
        assert!(
            matches!(error, SessionError::Persistence { ref detail } if detail.contains("no space")),
            "got {error:?}"
        );
        assert_eq!(
            log.rolled_back_to,
            vec![7],
            "rolled back to the pre-batch length"
        );
        assert_eq!(log.bytes, b"header\n", "no partial batch bytes survive");
        assert_eq!(
            log.syncs, 0,
            "a refused batch is never fsync'd as committed"
        );
    }
}
