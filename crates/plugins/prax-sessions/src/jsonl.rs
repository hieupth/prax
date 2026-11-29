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
//! - **symlink discipline**: the lock path and the log path are BOTH
//!   opened with `O_NOFOLLOW` — a planted symlink at either is refused,
//!   never followed (following one would point the lease, every append,
//!   and every torn-tail truncation at an arbitrary file); torn-tail
//!   truncation operates on the already-open descriptor, never re-opened
//!   by path. New log files are created 0600 and the data directory 0700
//!   (a session log is the user's transcript), and a freshly created
//!   log's directory entry is fsync'd once — a crash could otherwise
//!   lose the whole file though every line was fsync'd.
//! - **tail-checked appends**: every session append validates, under the
//!   lease, that the durable log ends exactly at the caller's snapshot;
//!   a handle whose in-memory seq is behind the durable log is refused
//!   (naming both seqs) instead of writing duplicate seqs, and a
//!   non-newline-terminated tail is truncated away first, so an append
//!   after an un-recovered crash never glues [torn][line] into one
//!   non-JSON line.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::core::{EventSink, SessionError, stale_snapshot};
use prax_contract::session::SessionId;
use prax_contract::text::char_safe_prefix;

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
    /// The log path holds a symlink. The sink refuses to follow it:
    /// following one would redirect every append and torn-tail
    /// truncation at an arbitrary, attacker-chosen file.
    #[error(
        "refusing symlinked session log {}: the log must live on a real file, not a symlink",
        path.display()
    )]
    SymlinkedLog {
        /// The log path that was refused because it is a symlink.
        path: PathBuf,
    },
    /// An I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// One held write lease: the open log descriptor, the held flock, and
/// the durable complete-line count (advanced by every batch this sink
/// lands, so the append-time tail check never re-reads the file).
type LeaseEntry = (File, nix::fcntl::Flock<File>, u64);

/// One JSONL-backed sink for many sessions under one data directory.
pub struct JsonlSink {
    dir: PathBuf,
    /// Per-session lease holder: the open log descriptor, the held
    /// flock, and the durable complete-line count. The count is taken
    /// from disk when the lease is acquired and advanced by every batch
    /// this sink lands, so the append-time tail check never re-reads the
    /// file per batch.
    leases: Mutex<BTreeMap<String, LeaseEntry>>,
    /// Directories fsync'd to bind a new log file's name — the probe
    /// for the new-file durability rule; the real fsync runs beside it.
    #[cfg(test)]
    dirs_synced: Mutex<Vec<PathBuf>>,
}

impl std::fmt::Debug for JsonlSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlSink")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl JsonlSink {
    /// Store sessions as JSONL files under `dir` (created if missing,
    /// mode 0700 — the logs under it are the user's transcripts).
    ///
    /// # Errors
    ///
    /// Returns [`JsonlError::Io`] when the directory cannot be created.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, JsonlError> {
        let dir = dir.into();
        // An existing directory keeps its mode; the mode applies to the
        // directories this call creates.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(Self {
            dir,
            leases: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            dirs_synced: Mutex::new(Vec::new()),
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
        if let Some((file, _lock, _lines)) = self
            .leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .get(&key)
        {
            return file.try_clone().map_err(JsonlError::Io);
        }
        let log_path = self.log_path(&SessionId(session_value));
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
        // The log gets the same discipline as the lock: O_NOFOLLOW (a
        // planted <id>.jsonl symlink would redirect every append and
        // torn-tail truncation at an arbitrary victim file — Round-3
        // confirmed) and 0600 at creation (the log is a transcript).
        let created = !log_path.exists();
        let log = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&log_path);
        let log = match log {
            Ok(log) => log,
            Err(error)
                if error.raw_os_error().map(nix::errno::Errno::from_raw)
                    == Some(nix::errno::Errno::ELOOP) =>
            {
                return Err(JsonlError::SymlinkedLog { path: log_path });
            }
            Err(error) => return Err(JsonlError::Io(error)),
        };
        // A freshly created log file's NAME is not yet durable: the
        // per-line fsyncs cannot bind a directory entry, so a crash right
        // after the first append could lose the whole file. One fsync of
        // the parent directory binds it.
        if created {
            self.fsync_log_dir()?;
        }
        // The tail check compares against the durable complete-line
        // count, taken from disk while the lease is held. A torn tail
        // carries no newline, so counting newlines counts complete lines.
        let durable_lines = complete_line_count(&std::fs::read(&log_path)?);
        let mut leases = self.leases.lock().expect("jsonl lease lock poisoned");
        leases.insert(key, (log.try_clone()?, lock, durable_lines));
        Ok(log)
    }

    /// Fsync the data directory (every log lives directly in it).
    fn fsync_log_dir(&self) -> std::io::Result<()> {
        #[cfg(test)]
        self.dirs_synced
            .lock()
            .expect("dirs-synced lock poisoned")
            .push(self.dir.clone());
        std::fs::File::open(&self.dir)?.sync_all()
    }

    /// The durable complete-line count for one session, acquiring the
    /// lease (and taking the count from disk) when not held yet.
    fn durable_lines(&self, session: &SessionId) -> Result<u64, JsonlError> {
        let key = session.0.to_string();
        if let Some((_, _, lines)) = self
            .leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .get(&key)
        {
            return Ok(*lines);
        }
        self.lease(session)?;
        Ok(self
            .leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .get(&key)
            .map_or(0, |(_, _, lines)| *lines))
    }

    /// Append `lines` through the held lease, serialized against every
    /// other writer on this sink by the lease map, and advance the
    /// durable line count. `expected_lines` is the tail check: `Some(n)`
    /// refuses (naming both seqs) unless the durable log currently holds
    /// exactly `n` lines; `None` appends unconditionally (the direct
    /// sink surface). The check, the write, and the count advance share
    /// one lock scope, so two stale handles cannot both pass.
    fn write_batch(
        &self,
        session: &SessionId,
        expected_lines: Option<u64>,
        lines: &[String],
    ) -> Result<(), SessionError> {
        let mut log = self.lease(session).map_err(|error| jsonl_failure(&error))?;
        let key = session.0.to_string();
        let mut leases = self.leases.lock().expect("jsonl lease lock poisoned");
        let (_, _, durable_lines) = leases
            .get_mut(&key)
            .expect("the lease acquired above is registered");
        match expected_lines {
            Some(expected) if *durable_lines != expected => {
                return Err(stale_snapshot(
                    expected.saturating_sub(1),
                    durable_lines.saturating_sub(1),
                ));
            }
            _ => {}
        }
        append_batch(&mut log, lines)?;
        *durable_lines += u64::try_from(lines.len()).expect("batch length fits u64");
        Ok(())
    }
}

/// The append surface of one open log file. A private seam over [`File`]
/// so the batch-atomic write/rollback behavior is testable with a
/// fault-injecting file.
trait LogFile {
    /// Append `bytes` at the end of the file (the log is opened in append
    /// mode, so the write always lands at the end).
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    /// Truncate the file back to `len` bytes and make that durable.
    fn roll_back_to(&mut self, len: u64) -> std::io::Result<()>;
    /// Flush the file to durable storage.
    fn durable_sync(&mut self) -> std::io::Result<()>;
    /// Drop a torn tail: truncate back to the last newline-terminated
    /// byte and return the kept length (an empty or clean file returns
    /// unchanged). An append must never write after non-newline-
    /// terminated bytes — [torn][line] would glue into one non-JSON line
    /// and brick the log's replay forever.
    fn repair_torn_tail(&mut self) -> std::io::Result<u64>;
}

impl LogFile for File {
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_all(bytes)
    }

    fn roll_back_to(&mut self, len: u64) -> std::io::Result<()> {
        self.set_len(len).and_then(|()| self.sync_all())
    }

    fn durable_sync(&mut self) -> std::io::Result<()> {
        self.sync_all()
    }

    fn repair_torn_tail(&mut self) -> std::io::Result<u64> {
        let size = self.metadata()?.len();
        if size == 0 {
            return Ok(0);
        }
        let mut last = [0u8; 1];
        // The descriptor is in append mode, so this seek moves a read
        // offset only: writes always land at the end regardless.
        self.seek(std::io::SeekFrom::End(-1))?;
        self.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(size);
        }
        let keep = last_newline_offset(self, size)?.unwrap_or(0);
        self.set_len(keep)?;
        self.sync_all()?;
        Ok(keep)
    }
}

/// Byte offset just past the last `\n` in the file (0 when it has none),
/// found by scanning backward in chunks.
fn last_newline_offset(file: &mut File, size: u64) -> std::io::Result<Option<u64>> {
    const CHUNK: u64 = 64 * 1024;
    let mut end = size;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let len = usize::try_from(end - start).expect("chunk length fits usize");
        let mut chunk = vec![0u8; len];
        file.seek(std::io::SeekFrom::Start(start))?;
        file.read_exact(&mut chunk)?;
        if let Some(position) = chunk.iter().rposition(|&byte| byte == b'\n') {
            let offset = start + u64::try_from(position).expect("chunk offset fits u64") + 1;
            return Ok(Some(offset));
        }
        end = start;
    }
    Ok(None)
}

/// Write one batch durably: the whole batch goes out as a single buffer
/// and is fsync'd before the caller commits it in memory. On any failure
/// the file is truncated back to its pre-batch length — a refused batch
/// must leave no partial bytes behind, or the next append would splice a
/// torn line into the middle of the log (a permanent hard stop on load).
fn append_batch(log: &mut dyn LogFile, lines: &[String]) -> Result<(), SessionError> {
    // An append repairs a torn tail first, under the lease: writing
    // after non-newline-terminated bytes glues [torn][line] into one
    // non-JSON line and bricks the log (Round-3 ledger). The repair is a
    // committed state change — it drops only crash garbage — so the
    // rollback target is the post-repair length.
    let start = log.repair_torn_tail().map_err(|error| io_failure(&error))?;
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
        self.write_batch(&session, None, lines)
    }

    /// The mtime walk over this sink's own directory (see
    /// [`list_recent_sessions`]): this backend writes one log file per
    /// session and fsyncs every batch, so file mtime order IS last
    /// durable-write order.
    fn list_recent(&self) -> Vec<(SessionId, std::time::SystemTime)> {
        list_recent_sessions(&self.dir)
    }

    /// Evict every held lease: each flock drops with its entry, so the
    /// lock files stop being flocked even though this sink (or the
    /// session store pinning it) stays alive. A later write simply
    /// re-acquires the lease — the tail check re-reads the durable line
    /// count at acquisition, so nothing written meanwhile is corrupted.
    fn release(&self) {
        self.leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .clear();
    }

    fn append_lines_on_tail(
        &self,
        session: SessionId,
        expected_events: u64,
        lines: &[String],
    ) -> Result<(), SessionError> {
        let expected_lines = expected_events
            .checked_add(1)
            .expect("event count fits u64");
        self.write_batch(&session, Some(expected_lines), lines)
    }

    fn create_session_log(
        &self,
        session: SessionId,
        header_line: &str,
    ) -> Result<(), SessionError> {
        let existing = self
            .durable_lines(&session)
            .map_err(|error| jsonl_failure(&error))?;
        if existing != 0 {
            return Err(SessionError::Persistence {
                detail: format!(
                    "session {} already has a durable log ({existing} lines)",
                    session.0
                ),
            });
        }
        self.write_batch(&session, Some(0), &[header_line.to_owned()])
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        // The lease is decided FIRST and the bytes are read under it: the
        // truncation point must come from a read made while the lease is
        // held, never from a pre-lease snapshot — a writer whose fsync'd
        // line lands between a stale read and the truncate would lose it
        // (Round-2 confirmed). The truncation reuses the descriptor the
        // lease opened — never re-opened by path, which would follow a
        // symlink swapped in after the O_NOFOLLOW open.
        let lease_file = match self.lease(&session) {
            Ok(file) => Some(file),
            Err(JsonlError::LeaseHeld { .. }) => None,
            Err(error) => return Err(jsonl_failure(&error)),
        };
        let path = self.log_path(&session);
        let bytes =
            read_back_torn_tail(&path, lease_file.as_ref()).map_err(|error| io_failure(&error))?;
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
                detail: format!(
                    "corrupt log line (not JSON): {}",
                    char_safe_prefix(bad, CORRUPT_LINE_SNIPPET_BYTES)
                ),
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

/// How much of a corrupt line an error message quotes, floored to a char
/// boundary — the full line can be megabytes.
const CORRUPT_LINE_SNIPPET_BYTES: usize = 80;

/// Complete lines in `bytes`: the writer only ever writes
/// newline-terminated lines and a torn tail carries no newline, so the
/// newline count is the complete-line count.
fn complete_line_count(bytes: &[u8]) -> u64 {
    let mut count = 0u64;
    for &byte in bytes {
        count += u64::from(byte == b'\n');
    }
    count
}

/// Read the log and truncate a torn tail away when we hold the write
/// lease (`lease_file` is the already-open log descriptor).
///
/// Without the lease the tail is excluded from the returned bytes but
/// never truncated: it may belong to a live writer in another process.
///
/// With the lease, the truncation point comes from the bytes just read,
/// and the truncate only fires when the descriptor's file is still
/// exactly those bytes' length — growth between the read and the
/// truncate invalidates the snapshot (it may hold a writer's fsync'd
/// lines), so the read is redone. Truncating a stale length would
/// destroy those lines.
fn read_back_torn_tail(path: &Path, lease_file: Option<&File>) -> std::io::Result<Vec<u8>> {
    for _ in 0..TAIL_RECOVERY_RETRIES {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let complete_len = complete_prefix_len(&bytes);
        let Some(file) = lease_file else {
            return Ok(bytes); // a foreign lease's tail is not ours to truncate
        };
        if complete_len == bytes.len() {
            return Ok(bytes); // nothing to truncate
        }
        // fstat on the held descriptor — the same file a truncate would
        // hit, never a path lookup that a swapped-in symlink could steer
        // elsewhere.
        let unchanged = file.metadata()?.len() == u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if !unchanged {
            continue; // grew (or shrank) under us: stale snapshot, re-read
        }
        file.set_len(u64::try_from(complete_len).expect("prefix length fits u64"))?;
        file.sync_all()?;
        return Ok(bytes);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "log kept growing while recovering its torn tail; truncation refused",
    ))
}

fn line_is_json(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok()
}

fn jsonl_failure(error: &JsonlError) -> SessionError {
    SessionError::Persistence {
        detail: error.to_string(),
    }
}

/// Every session with a durable log under `dir`, most recently modified
/// first — the listing the contract [`SessionStore`] deliberately lacks
/// (it names no filesystem).
///
/// The heuristic, documented because it is a heuristic: this backend
/// writes one `<uuid>.jsonl` file per session directly in its data
/// directory and fsyncs every batch, so the file mtime advances exactly
/// at each durable write — mtime order is last-write order. Anything
/// else in the directory (`<id>.jsonl.lock` files, foreign files) and
/// any name that does not parse as `<uuid>.jsonl` is skipped, and a
/// directory that cannot be read (not created yet) lists as empty. For
/// callers already committed to the JSONL layout (the TUI's
/// `--continue`); the store contract stays filesystem-free.
#[must_use]
pub fn list_recent_sessions(dir: &Path) -> Vec<(SessionId, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(SessionId, std::time::SystemTime)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(".jsonl")?.parse().ok()?;
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()?;
            Some((SessionId(id), modified))
        })
        .collect();
    found.sort_by_key(|&(_, modified)| std::cmp::Reverse(modified));
    found
}

fn io_failure(error: &std::io::Error) -> SessionError {
    SessionError::Persistence {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{JsonlSink, LogFile, append_batch};
    use crate::core::{EventSink, SessionError};
    use prax_contract::session::SessionId;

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

        fn repair_torn_tail(&mut self) -> io::Result<u64> {
            let keep = self
                .bytes
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |position| position + 1);
            self.bytes.truncate(keep);
            Ok(u64::try_from(keep).unwrap_or(u64::MAX))
        }
    }

    #[test]
    fn append_batch_repairs_a_torn_tail_before_appending() {
        let mut log = FakeLog {
            bytes: b"header\ntorn-partial".to_vec(),
            ..FakeLog::default()
        };
        append_batch(&mut log, &["fresh".to_owned()]).expect("appends after the repair");
        assert_eq!(
            log.bytes, b"header\nfresh\n",
            "the torn tail is truncated away first, never glued under the new line"
        );
    }

    /// RED (lease): the sink held every acquired lease until its own
    /// drop — and the sink outlives stack teardown (pinned by consumers
    /// of the session store), so the flock outlived `Host::shutdown`
    /// forever and a second boot over the same data dir in the same
    /// process was locked out. `release` evicts the leases: an outside
    /// non-blocking flock wins afterwards, and the sink stays usable —
    /// a further append re-acquires the lease and lands.
    #[test]
    fn release_lets_the_lease_go_and_the_sink_stays_usable() {
        use nix::fcntl::{Flock, FlockArg};

        let dir = std::env::temp_dir().join(format!("prax-jsonl-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = JsonlSink::open(&dir).expect("opens");
        let session_id = uuid::Uuid::new_v4();
        sink.create_session_log(SessionId(session_id), "{}")
            .expect("creates the log (and takes the lease)");
        let lock_path = dir.join(format!("{session_id}.jsonl.lock"));

        // While held: an outside non-blocking flock is refused.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("the lock file exists");
        assert!(
            Flock::lock(held, FlockArg::LockExclusiveNonblock).is_err(),
            "the lease is held before the release"
        );

        sink.release();
        let released = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("the lock file still exists");
        assert!(
            Flock::lock(released, FlockArg::LockExclusiveNonblock).is_ok(),
            "after the release the outside flock wins"
        );

        // The sink stays usable: the next append re-acquires and lands.
        sink.append_lines_on_tail(SessionId(session_id), 0, &[r#"{"seq":0}"#.to_owned()])
            .expect("the released sink re-acquires and appends");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A freshly created log file's directory entry is fsync'd once (a
    /// crash could otherwise lose the whole file though every line was
    /// fsync'd); an existing log never re-fsyncs the directory.
    #[test]
    fn a_newly_created_log_fsyncs_its_directory_once() {
        let dir = std::env::temp_dir().join(format!("prax-jsonl-dirsync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = JsonlSink::open(&dir).expect("opens");
        let uuid = uuid::Uuid::new_v4();
        store
            .create_session_log(SessionId(uuid), "{}")
            .expect("creates the log");
        assert_eq!(
            store
                .dirs_synced
                .lock()
                .expect("dirs-synced lock poisoned")
                .len(),
            1,
            "exactly one directory fsync binds the new log file's name"
        );
        store
            .append_lines_on_tail(SessionId(uuid), 0, &[r#"{"seq":0}"#.to_owned()])
            .expect("appends to the existing log");
        assert_eq!(
            store
                .dirs_synced
                .lock()
                .expect("dirs-synced lock poisoned")
                .len(),
            1,
            "an existing log never re-fsyncs the directory"
        );
        std::fs::remove_dir_all(&dir).ok();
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

    /// The listing: only `<uuid>.jsonl` files count, newest mtime
    /// first — lock files and foreign names are skipped, and a missing
    /// directory lists as empty (nothing persisted yet).
    #[test]
    fn list_recent_sessions_names_logs_newest_first() {
        use super::list_recent_sessions;

        let dir = std::env::temp_dir().join(format!("prax-list-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let older = SessionId(
            "11111111-1111-1111-1111-111111111111"
                .parse()
                .expect("uuid"),
        );
        let newer = SessionId(
            "22222222-2222-2222-2222-222222222222"
                .parse()
                .expect("uuid"),
        );
        std::fs::write(dir.join(format!("{}.jsonl", older.0)), "{\"header\":{}}\n")
            .expect("write the older log");
        // Distinct mtimes even on coarse-granularity filesystems.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join(format!("{}.jsonl", newer.0)), "{\"header\":{}}\n")
            .expect("write the newer log");
        std::fs::write(
            dir.join(format!("{}.jsonl.lock", newer.0)),
            std::process::id().to_string(),
        )
        .expect("write lock noise");
        std::fs::write(dir.join("notes.txt"), "not a session").expect("write foreign noise");

        let listed = list_recent_sessions(&dir);
        assert_eq!(listed.len(), 2, "only real logs list: {listed:?}");
        assert_eq!(
            listed[0].0, newer,
            "the later-modified log lists first: {listed:?}"
        );
        assert_eq!(listed[1].0, older, "the older log lists second");

        assert!(
            list_recent_sessions(&dir.join("absent")).is_empty(),
            "a directory that does not exist lists as empty"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The store seam the gateway's listing serves (`--continue` over
    /// HTTP): two sessions created through a real sink list newest
    /// first — the sink's own directory walk behind
    /// `EventSink::list_recent`.
    #[test]
    fn the_sink_lists_its_own_sessions_newest_first() {
        use crate::core::EventSink;

        let dir = std::env::temp_dir().join(format!("prax-sink-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = JsonlSink::open(&dir).expect("the sink opens");
        let older = SessionId(
            "33333333-3333-3333-3333-333333333333"
                .parse()
                .expect("uuid"),
        );
        let newer = SessionId(
            "44444444-4444-4444-4444-444444444444"
                .parse()
                .expect("uuid"),
        );
        sink.create_session_log(older.clone(), "{\"header\":{}}\n")
            .expect("the older log is created");
        // Distinct mtimes even on coarse-granularity filesystems.
        std::thread::sleep(std::time::Duration::from_millis(20));
        sink.create_session_log(newer.clone(), "{\"header\":{}}\n")
            .expect("the newer log is created");

        let listed = sink.list_recent();
        assert_eq!(listed.len(), 2, "both durable logs list: {listed:?}");
        assert_eq!(
            listed[0].0, newer,
            "the later-created log lists first: {listed:?}"
        );
        assert_eq!(listed[1].0, older, "the older log lists second");
        std::fs::remove_dir_all(&dir).ok();
    }
}
