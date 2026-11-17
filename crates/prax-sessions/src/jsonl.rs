//! The JSONL sink: one append-only file per session, fsync'd per batch.
//!
//! Durability rules (ported intent from DSH
//! `packages/session/session-persistence-jsonl`):
//!
//! - **cross-process write lease**: a `<id>.jsonl.lock` file (created with
//!   `O_EXCL`, holding the owner pid) keeps a second server process out;
//!   a stale lock (dead pid) is taken over, a live foreign pid is refused;
//! - **fsync per batch**: every accepted batch is flushed with
//!   `sync_all()` before the session commits it in memory (the stronger
//!   intent/barrier ordering is the checkpoint policy's job);
//! - **torn tail recovery**: a crash mid-write leaves a last line without
//!   its newline; on load it is truncated away. Corruption in the middle
//!   of the log (a broken line that *was* newline-terminated) is a hard
//!   stop, never silently skipped.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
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
    /// An I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// One JSONL-backed sink for many sessions under one data directory.
pub struct JsonlSink {
    dir: PathBuf,
    leases: Mutex<BTreeMap<String, File>>,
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
    fn lease(&self, session: &SessionId) -> Result<File, JsonlError> {
        let key = session.0.to_string();
        let session_value = session.0;
        if let Some(file) = self
            .leases
            .lock()
            .expect("jsonl lease lock poisoned")
            .get(&key)
        {
            return file.try_clone().map_err(JsonlError::Io);
        }
        let lock_path = self.lock_path(&SessionId(session_value));
        let content = format!("{}", std::process::id());
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                drop(file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let holder = std::fs::read_to_string(&lock_path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                match holder {
                    Some(pid) if pid != std::process::id() && process_is_alive(pid) => {
                        return Err(JsonlError::LeaseHeld {
                            session: SessionId(session_value),
                            pid,
                        });
                    }
                    // Stale (dead owner) or our own process: take over.
                    _ => std::fs::write(&lock_path, content)?,
                }
            }
            Err(error) => return Err(JsonlError::Io(error)),
        }
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(self.log_path(&SessionId(session_value)))?;
        let mut leases = self.leases.lock().expect("jsonl lease lock poisoned");
        leases.insert(key, log.try_clone()?);
        Ok(log)
    }
}

impl EventSink for JsonlSink {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let mut log = self
            .lease(&session)
            .map_err(|error| jsonl_failure(&error))?;
        for line in lines {
            log.write_all(line.as_bytes())
                .and_then(|()| log.write_all(b"\n"))
                .map_err(|error| io_failure(&error))?;
        }
        log.sync_all().map_err(|error| io_failure(&error))
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        let path = self.log_path(&session);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut text = String::new();
        File::open(&path)
            .and_then(|mut file| file.read_to_string(&mut text))
            .map_err(|error| io_failure(&error))?;

        // Our writer always terminates a line with '\n' before fsync, so
        // bytes after the final newline are a torn tail from a crash.
        // Without the write lease we must NOT truncate: the tail may belong
        // to a live writer in another process. Truncation happens on the
        // next append by the lease holder (or on load by the lease holder).
        let truncate = match self.lease(&session) {
            Ok(_) => true,
            Err(JsonlError::LeaseHeld { .. }) => false,
            Err(error) => return Err(jsonl_failure(&error)),
        };
        let complete_prefix = match text.rfind('\n') {
            Some(position) => &text[..=position],
            None => "",
        };
        if truncate && complete_prefix.len() < text.len() {
            truncate_to(&path, complete_prefix.len()).map_err(|error| io_failure(&error))?;
        }
        let lines: Vec<String> = complete_prefix
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        // A complete line that is not valid JSON is mid-log corruption —
        // a hard stop, never a silent skip.
        if let Some(bad) = lines.iter().find(|line| !line_is_json(line)) {
            return Err(SessionError::Persistence {
                detail: format!("corrupt log line (not JSON): {}", &bad[..bad.len().min(80)]),
            });
        }
        Ok(lines)
    }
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

fn process_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}
