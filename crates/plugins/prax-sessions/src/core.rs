//! The session core: creation, append, live subscription, projection.
//!
//! Ported behavior (DSH `packages/core/session/src/index.ts`):
//!
//! - `seq` is assigned by **contiguity**: an accepted event's seq equals
//!   the log length before it, so accepted batches never leave gaps.
//! - a batch is validated **whole** before anything commits — a failing
//!   append leaves log and projection untouched.
//! - **reentrant append is refused**: an observer notified during publish
//!   cannot append to the same session on the same thread (DSH throws
//!   "session append cannot reenter").
//! - observer failures are contained: a broken subscriber never fails the
//!   commit that already happened.
//!
//! Deliberate differences from DSH (porting notes, see PORTING.md):
//! transition-level validation grows with the agent loop instead of being
//! ported wholesale now; crash repair of unanswered tool calls is the
//! loop's job, not the session's.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use prax_contract::session::{AssistantDelta, SessionId, SessionSeq};
use prax_contract::session::{
    OperationEvent, OperationId, SESSION_FORMAT_VERSION, SessionEvent, SessionEventData,
    SessionHeader, SessionLog, SessionStore, Timestamp,
};
use tokio::sync::broadcast;

// The error, the clock, and the model-visible projection moved to the
// contract with the store seam (consumers of the seam name no plugin
// type); re-exported so the crate's public surface keeps its shape.
pub use prax_contract::session::{SessionError, now_millis};

/// Where a session's committed events are durably stored. Implemented by
/// the JSONL backend plugin; tests use an in-memory sink.
pub trait EventSink: Send + Sync {
    /// Persist one already-validated batch of wire lines, in order.
    ///
    /// # Errors
    ///
    /// Returns the backend's failure; the session treats it as a refused
    /// commit (the log does not advance).
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError>;

    /// Reload every stored line for one session, oldest first.
    ///
    /// # Errors
    ///
    /// Returns the backend's failure (a corrupted middle of the log is a
    /// hard stop; a torn tail should already have been truncated).
    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError>;

    /// Create a session log whose only content is `header_line`, refusing
    /// when anything is already stored under `session`.
    ///
    /// The existence check and the write are one atomic step for backends
    /// that can make them so (both in-crate sinks do); the provided
    /// default validates, then appends.
    ///
    /// # Errors
    ///
    /// [`SessionError::Persistence`] when a log already exists under the
    /// session; otherwise the backend's failure, with nothing written.
    fn create_session_log(
        &self,
        session: SessionId,
        header_line: &str,
    ) -> Result<(), SessionError> {
        if !self.load_lines(SessionId(session.0))?.is_empty() {
            return Err(SessionError::Persistence {
                detail: format!("session {} already has a durable log", session.0),
            });
        }
        self.append_lines(SessionId(session.0), &[header_line.to_owned()])
    }

    /// Persist one batch only while the durable log still ends exactly
    /// where the caller's snapshot ends: `expected_events` is the caller's
    /// committed event count (the header excluded). A handle whose
    /// in-memory seq is behind the durable log is refused here instead of
    /// writing seqs the log already has — a duplicate seq would fail the
    /// contiguity contract on every later replay, bricking the log.
    ///
    /// The validation and the write are one atomic step for backends that
    /// can make them so (both in-crate sinks do); the provided default
    /// validates, then appends.
    ///
    /// # Errors
    ///
    /// [`SessionError::Persistence`] naming both seqs when the durable
    /// log does not end at the caller's snapshot; otherwise the backend's
    /// failure, with nothing written.
    fn append_lines_on_tail(
        &self,
        session: SessionId,
        expected_events: u64,
        lines: &[String],
    ) -> Result<(), SessionError> {
        let durable_events = u64::try_from(
            self.load_lines(SessionId(session.0))?
                .len()
                .saturating_sub(1),
        )
        .expect("event count fits u64");
        if durable_events != expected_events {
            return Err(stale_snapshot(expected_events, durable_events));
        }
        self.append_lines(SessionId(session.0), lines)
    }

    /// Release every resource the backend holds ACROSS calls (a JSONL
    /// sink's cross-process write leases, its cached descriptors). The
    /// composition root calls this when the owning stack shuts down:
    /// the sink can outlive the stack — pinned by consumers of the
    /// session store — and with it every lease it holds, which would
    /// otherwise keep `<session>.jsonl.lock` flocked forever in-process.
    /// The sink stays usable after the release: a later write simply
    /// re-acquires what it needs. The default is a no-op — a backend
    /// that holds nothing across calls has nothing to release.
    fn release(&self) {}

    /// Every durable session this backend stores, most recently written
    /// first: `(id, last durable write)` pairs. The default lists
    /// nothing — a backend without a durable listing (memory-only)
    /// keeps the honest empty answer.
    fn list_recent(&self) -> Vec<(SessionId, std::time::SystemTime)> {
        Vec::new()
    }
}

/// The refusal for a handle whose in-memory tail is behind the durable
/// log: appending would write seqs the log already has.
pub(crate) fn stale_snapshot(expected_events: u64, durable_events: u64) -> SessionError {
    SessionError::Persistence {
        detail: format!(
            "stale session snapshot: the handle ends at seq {expected_events} but the durable \
             log ends at seq {durable_events}; refusing to append seqs the durable log already \
             has — reopen the session"
        ),
    }
}

/// An in-memory [`EventSink`]: durable within the process, gone with it.
/// Useful for tests and for sessions explicitly configured as volatile.
#[derive(Debug, Default)]
pub struct InMemorySink {
    logs: Mutex<BTreeMap<String, Vec<String>>>,
}

impl InMemorySink {
    /// An empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl EventSink for InMemorySink {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let mut logs = self.logs.lock().expect("in-memory sink lock poisoned");
        logs.entry(session.0.to_string())
            .or_default()
            .extend_from_slice(lines);
        Ok(())
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        Ok(self
            .logs
            .lock()
            .expect("in-memory sink lock poisoned")
            .get(&session.0.to_string())
            .cloned()
            .unwrap_or_default())
    }

    /// Atomic: the emptiness check and the header write share one lock,
    /// so two cores over one sink cannot both create the same log.
    fn create_session_log(
        &self,
        session: SessionId,
        header_line: &str,
    ) -> Result<(), SessionError> {
        let mut logs = self.logs.lock().expect("in-memory sink lock poisoned");
        let log = logs.entry(session.0.to_string()).or_default();
        if !log.is_empty() {
            return Err(SessionError::Persistence {
                detail: format!("session {} already has a durable log", session.0),
            });
        }
        log.push(header_line.to_owned());
        Ok(())
    }

    /// Atomic: the tail check and the batch extend share one lock, so
    /// two stale handles cannot both pass it and write duplicate seqs.
    fn append_lines_on_tail(
        &self,
        session: SessionId,
        expected_events: u64,
        lines: &[String],
    ) -> Result<(), SessionError> {
        let mut logs = self.logs.lock().expect("in-memory sink lock poisoned");
        let log = logs.entry(session.0.to_string()).or_default();
        let durable_events =
            u64::try_from(log.len().saturating_sub(1)).expect("event count fits u64");
        if durable_events != expected_events {
            return Err(stale_snapshot(expected_events, durable_events));
        }
        log.extend_from_slice(lines);
        Ok(())
    }
}

thread_local! {
    /// Sessions currently publishing on this thread; guards against
    /// reentrant appends from observer callbacks (DSH parity).
    static PUBLISHING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The live state of one session log.
struct LogState {
    header: SessionHeader,
    events: Vec<SessionEvent>,
}

impl LogState {
    fn next_seq(&self) -> SessionSeq {
        SessionSeq(u64::try_from(self.events.len()).expect("event count fits u64"))
    }
}

/// A live session handle: the only way to append or read one session.
///
/// Cloning gives another handle to the *same* log; one append at a time
/// (the append lock), batch-atomic. The state lock guards only the event
/// vector, so readers never wait on persistence I/O.
#[derive(Clone)]
pub struct SessionHandle {
    append_lock: Arc<Mutex<()>>,
    state: Arc<Mutex<LogState>>,
    sink: Arc<dyn EventSink>,
    live: broadcast::Sender<SessionEvent>,
    /// Volatile in-flight token fragments: published straight from the
    /// model stream, never ledgered (no seq, no sink, no replay).
    transient: broadcast::Sender<prax_contract::session::AssistantDelta>,
    id: SessionId,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("id", &self.id)
            .field("seq", &self.seq())
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// The session identity.
    #[must_use]
    pub fn id(&self) -> SessionId {
        SessionId(self.id.0)
    }

    /// The header (format version, creation time, parent).
    ///
    /// # Panics
    ///
    /// Panics if the session lock is poisoned.
    #[must_use]
    pub fn header(&self) -> SessionHeader {
        self.state
            .lock()
            .expect("session lock poisoned")
            .header
            .clone()
    }

    /// The committed event count (equal to the next seq).
    ///
    /// # Panics
    ///
    /// Panics if the session lock is poisoned.
    #[must_use]
    pub fn seq(&self) -> SessionSeq {
        self.state.lock().expect("session lock poisoned").next_seq()
    }

    /// Commit a batch of events atomically: validate every payload, assign
    /// contiguous seqs, persist, then publish. A failure at any step leaves
    /// the log exactly as it was.
    ///
    /// # Errors
    ///
    /// [`SessionError::NotSerializable`] refuses the whole batch before any
    /// commit; [`SessionError::Persistence`] rolls back the in-memory log;
    /// [`SessionError::ReentrantAppend`] refuses same-thread reentry from
    /// an observer.
    pub fn append(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        PUBLISHING.with(|publishing| {
            // Bind to a named local so the borrow ends before `borrow_mut`
            // (a borrow in an `if` condition would live to the statement end).
            let reentrant = publishing
                .borrow()
                .iter()
                .any(|id| id == &self.id.0.to_string());
            if reentrant {
                return Err(SessionError::ReentrantAppend);
            }
            publishing.borrow_mut().push(self.id.0.to_string());
            let guard = ReentrancyGuard {
                id: self.id.0.to_string(),
            };
            let committed = self.append_inner(batch, now);
            drop(guard);
            committed
        })
    }

    fn append_inner(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        // Under the append lock: assign seqs, wire-serialize the WHOLE
        // batch, persist, then commit in memory — any failure leaves log
        // and projection untouched. The state lock is held only for the
        // tiny commit extend, never across sink I/O.
        let _append = self.append_lock.lock().expect("append lock poisoned");
        let base = self.state.lock().expect("session lock poisoned").next_seq();
        let events: Vec<SessionEvent> = batch
            .into_iter()
            .enumerate()
            .map(|(index, data)| SessionEvent {
                seq: SessionSeq(base.0 + u64::try_from(index).expect("index fits u64")),
                time: now,
                data,
            })
            .collect();
        // A compaction marker's cutoff must cut exactly at the marker's
        // own seq: the projection fold drops every event at or before
        // `through_seq` and clears everything before the marker, so an
        // event committed between the summarizer's snapshot and this
        // commit (seq in `(through_seq, marker_seq)`) would be silently
        // destroyed — neither in the summary nor model-visible. The
        // append lock makes this check and the commit one atomic step, so
        // the race window between snapshot and marker cannot
        // produce a committed lie.
        for (index, event) in events.iter().enumerate() {
            if let SessionEventData::Compaction { through_seq, .. } = &event.data {
                let marker_seq = base.0 + u64::try_from(index).expect("index fits u64");
                if through_seq.0.checked_add(1) != Some(marker_seq) {
                    return Err(SessionError::Persistence {
                        detail: format!(
                            "refusing compaction marker: its cutoff through_seq {} must equal \
                             the seq immediately before the marker (the marker would take seq \
                             {marker_seq}), or events committed after the summarized snapshot \
                             are silently dropped — re-run compaction on the current log",
                            through_seq.0
                        ),
                    });
                }
            }
        }
        let lines: Vec<String> = events
            .iter()
            .map(prax_contract::wire::to_line)
            .collect::<Result<Vec<_>, _>>()?;

        // Seqs are contiguous from zero, so the committed count IS the
        // next seq: the sink refuses unless the durable log ends exactly
        // here — a handle whose snapshot is behind the durable log never
        // writes duplicate seqs (Round-3 confirmed).
        self.sink
            .append_lines_on_tail(SessionId(self.id.0), base.0, &lines)?;
        self.state
            .lock()
            .expect("session lock poisoned")
            .events
            .extend(events.iter().cloned());

        // Publish; observer failures must not undo the commit.
        for event in &events {
            let _ = self.live.send(event.clone());
        }
        Ok(events)
    }

    /// Committed events with `seq >= from` (all events when `None`).
    ///
    /// # Panics
    ///
    /// Panics if the session lock is poisoned.
    #[must_use]
    pub fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent> {
        let state = self.state.lock().expect("session lock poisoned");
        match from {
            Some(from) => state
                .events
                .iter()
                .filter(|event| event.seq >= from)
                .cloned()
                .collect(),
            None => state.events.clone(),
        }
    }

    /// Subscribe to live commits from now on. The channel holds a bounded
    /// backlog: a subscriber that falls further behind receives `RecvError`
    /// with `TryRecvError::Lagged`-style gaps — treat live feed as
    /// best-effort and re-read [`events`](Self::events) (the durable truth)
    /// after any gap.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.live.subscribe()
    }

    /// Subscribe to the transient token-delta feed (lossy, live only —
    /// a late subscriber simply sees nothing until the next fragment).
    #[must_use]
    pub fn subscribe_transient(
        &self,
    ) -> broadcast::Receiver<prax_contract::session::AssistantDelta> {
        self.transient.subscribe()
    }

    /// Publish one transient delta. Synchronous and lock-free by
    /// design: the model loop calls it per fragment without touching
    /// the append lock or the ledger.
    pub fn publish_transient(&self, delta: prax_contract::session::AssistantDelta) {
        // A send failure only means nobody is listening right now —
        // exactly the lossy contract.
        let _ = self.transient.send(delta);
    }

    /// The model-visible projection of the committed log. Compaction
    /// markers replace the summarized prefix with the summary here —
    /// the log itself is never rewritten.
    ///
    /// # Panics
    ///
    /// Panics if the session lock is poisoned.
    #[must_use]
    pub fn projection(&self) -> crate::projection::Projection {
        crate::projection::fold(&self.state.lock().expect("session lock poisoned").events)
    }

    /// Whether the log already holds a `Settled` record for `operation`.
    /// The checkpoint policy refuses a second settlement on this.
    pub(crate) fn is_settled(&self, operation: &OperationId) -> bool {
        self.state
            .lock()
            .expect("session lock poisoned")
            .events
            .iter()
            .any(|event| {
                matches!(
                    &event.data,
                    SessionEventData::Operation(OperationEvent::Settled {
                        operation: settled,
                        ..
                    }) if settled.0 == operation.0
                )
            })
    }
}

/// The contract seam over the concrete handle: every method is the
/// inherent one above, so a consumer holding
/// `prax_contract::session::SessionHandle` sees exactly the concrete
/// behavior.
impl SessionLog for SessionHandle {
    fn id(&self) -> SessionId {
        SessionHandle::id(self)
    }

    fn append(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        SessionHandle::append(self, batch, now)
    }

    fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent> {
        SessionHandle::events(self, from)
    }

    fn projection(&self) -> prax_contract::session::Projection {
        SessionHandle::projection(self)
    }

    fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        SessionHandle::subscribe(self)
    }

    fn subscribe_transient(&self) -> broadcast::Receiver<AssistantDelta> {
        SessionHandle::subscribe_transient(self)
    }

    fn publish_transient(&self, delta: AssistantDelta) {
        SessionHandle::publish_transient(self, delta);
    }

    fn is_settled(&self, operation: &OperationId) -> bool {
        SessionHandle::is_settled(self, operation)
    }
}

/// Pops the session id from the reentrancy stack when dropped, even on
/// early return.
struct ReentrancyGuard {
    id: String,
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        PUBLISHING.with(|publishing| {
            // Bind outside the `if let`: an `if let` scrutinee borrow would
            // live through the whole block and clash with `borrow_mut`.
            let position = publishing.borrow().iter().position(|id| id == &self.id);
            if let Some(position) = position {
                publishing.borrow_mut().remove(position);
            }
        });
    }
}

/// The registry of live sessions: the concrete store behind the
/// `prax/session-store` slot (published as
/// [`SessionStoreSlot`](prax_contract::session::SessionStoreSlot), never
/// under its own type).
pub struct SessionCore {
    sessions: Mutex<BTreeMap<String, SessionHandle>>,
    sink: Arc<dyn EventSink>,
}

impl std::fmt::Debug for SessionCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCore").finish_non_exhaustive()
    }
}

impl SessionCore {
    /// Build a core over one sink. Every session created or opened here
    /// persists through it.
    #[must_use]
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self {
            sessions: Mutex::new(BTreeMap::new()),
            sink,
        }
    }

    /// Create a fresh session (optionally under a parent, for subagent
    /// lineage) and commit its header. The id is minted here — the one
    /// minting path; a caller that already owns the identity (the
    /// delegation ledger names the child session before it exists) uses
    /// [`SessionCore::create_with_id`] instead.
    ///
    /// # Panics
    ///
    /// Panics if the session-core lock is poisoned.
    ///
    /// # Errors
    ///
    /// Returns the first persistence failure; nothing is registered then.
    pub fn create(
        &self,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        self.create_with_id(SessionId(uuid::Uuid::new_v4()), parent, now)
    }

    /// Create the session with the caller's `id` (optionally under a
    /// parent, for subagent lineage) and commit its header. This is the
    /// path for an identity minted upstream — the delegation ledger
    /// records the child session before the child runs, so the executor
    /// must materialize EXACTLY that id for the durable lineage to name
    /// a session that opens.
    ///
    /// A duplicate id is refused before anything durable happens: a
    /// second header for an existing log would corrupt its replay (open
    /// reads the first header and replays the remainder as events). The
    /// duplicate check, the durable create, and the registry insert share
    /// one lock scope, and the durable create itself is atomic-on-empty —
    /// so two concurrent creates of one id yield exactly one live handle,
    /// within this core and across cores or processes sharing a sink.
    ///
    /// # Panics
    ///
    /// Panics if the session-core lock is poisoned.
    ///
    /// # Errors
    ///
    /// [`SessionError::Persistence`] when a session with this id already
    /// exists — live in the registry or durable in the sink —; otherwise
    /// the first persistence failure, with nothing registered then.
    pub fn create_with_id(
        &self,
        id: SessionId,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        let id_value = id.0;
        let key = id_value.to_string();
        let header = SessionHeader {
            version: SESSION_FORMAT_VERSION,
            id,
            created_at: now,
            parent_session: parent,
        };
        let header_line =
            serde_json::to_string(&header).map_err(|error| SessionError::Persistence {
                detail: error.to_string(),
            })?;
        let header_wire =
            serde_json::json!({ "header": serde_json::from_str::<serde_json::Value>(&header_line)
                .map_err(|error| SessionError::Persistence { detail: error.to_string() })? })
            .to_string();
        let handle = SessionHandle {
            append_lock: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(LogState {
                header,
                events: Vec::new(),
            })),
            sink: Arc::clone(&self.sink),
            live: broadcast::channel(256).0,
            transient: broadcast::channel(256).0,
            id: SessionId(id_value),
        };
        // ONE lock scope covers the duplicate check, the durable header
        // create, and the registry insert. The old shape checked under one
        // scope and inserted under a later one, with the durable append in
        // between: two concurrent creates of one id both passed the check
        // and both committed a header — two live handles with independent
        // append locks, and a replay-breaking double header (Round-3
        // confirmed). The sink-side create is atomic-on-empty too, so two
        // cores over one sink — separate registries — are excluded as
        // well; across processes the write lease serializes it.
        let mut sessions = self.sessions.lock().expect("session core lock poisoned");
        if sessions.contains_key(&key) {
            return Err(SessionError::Persistence {
                detail: format!("session {id_value} already exists"),
            });
        }
        self.sink
            .create_session_log(SessionId(id_value), &header_wire)?;
        sessions.insert(key, handle.clone());
        Ok(handle)
    }

    /// Open a session by id: a live one, or restored from the sink.
    ///
    /// Two concurrent opens of one id yield the same live handle: a
    /// replay never overwrites a registry entry that appeared while it was
    /// loading (two handles would race on one log with two independent
    /// append locks).
    ///
    /// # Panics
    ///
    /// Panics if the session-core lock is poisoned.
    ///
    /// # Errors
    ///
    /// [`SessionError::UnknownSession`] when nothing is stored under the
    /// id; [`SessionError::Persistence`] when the stored log cannot be
    /// replayed — including a log whose header version differs from
    /// [`SESSION_FORMAT_VERSION`] or whose seqs are not contiguous from
    /// zero.
    pub fn open(&self, id: &SessionId) -> Result<SessionHandle, SessionError> {
        let key = id.0.to_string();
        if let Some(handle) = self
            .sessions
            .lock()
            .expect("session core lock poisoned")
            .get(&key)
        {
            return Ok(handle.clone());
        }
        let id_value = id.0;
        let lines = self.sink.load_lines(SessionId(id_value))?;
        let mut header: Option<SessionHeader> = None;
        let mut events = Vec::with_capacity(lines.len());
        for line in &lines {
            let value: serde_json::Value =
                serde_json::from_str(line).map_err(|error| SessionError::Persistence {
                    detail: format!("corrupt log line: {error}"),
                })?;
            if value.get("header").is_some() {
                let parsed: SessionHeader = serde_json::from_value(value["header"].clone())
                    .map_err(|error| SessionError::Persistence {
                        detail: format!("corrupt header: {error}"),
                    })?;
                // [`SESSION_FORMAT_VERSION`] is declared as the single bump
                // point, so open must enforce it the moment the header is
                // read — before any event decode: a foreign-schema log can
                // carry event shapes this build cannot decode, and gating
                // late would refuse with a misleading wire error instead of
                // naming the version mismatch (BUGS-BACKLOG wire/version).
                if parsed.version != SESSION_FORMAT_VERSION {
                    return Err(SessionError::Persistence {
                        detail: format!(
                            "session log format version {} is not supported: this build expects \
                             {SESSION_FORMAT_VERSION}",
                            parsed.version
                        ),
                    });
                }
                header = Some(parsed);
            } else {
                events.push(prax_contract::wire::from_line(line)?);
            }
        }
        let Some(header) = header else {
            return Err(SessionError::UnknownSession);
        };
        replay_is_contiguous(&events)?;
        let fresh = SessionHandle {
            append_lock: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(LogState { header, events })),
            sink: Arc::clone(&self.sink),
            live: broadcast::channel(256).0,
            transient: broadcast::channel(256).0,
            id: SessionId(id_value),
        };
        let mut sessions = self.sessions.lock().expect("session core lock poisoned");
        // A concurrent `open` of the same id may have finished its replay
        // and inserted while we were loading. Its handle is already live —
        // hand it out instead of overwriting the registry entry.
        if let Some(existing) = sessions.get(&key) {
            return Ok(existing.clone());
        }
        sessions.insert(key, fresh.clone());
        Ok(fresh)
    }
}

/// The contract seam over the concrete core: each method is the inherent
/// one, handing the live handle out behind the contract facade.
impl SessionStore for SessionCore {
    fn create(
        &self,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<prax_contract::session::SessionHandle, SessionError> {
        SessionCore::create(self, parent, now)
            .map(|handle| prax_contract::session::SessionHandle::new(Arc::new(handle)))
    }

    fn create_with_id(
        &self,
        id: SessionId,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<prax_contract::session::SessionHandle, SessionError> {
        SessionCore::create_with_id(self, id, parent, now)
            .map(|handle| prax_contract::session::SessionHandle::new(Arc::new(handle)))
    }

    fn open(&self, id: &SessionId) -> Result<prax_contract::session::SessionHandle, SessionError> {
        SessionCore::open(self, id)
            .map(|handle| prax_contract::session::SessionHandle::new(Arc::new(handle)))
    }

    fn list_recent(&self) -> Vec<(SessionId, Timestamp)> {
        // The sink's last-write times are wall-clock: fold them into the
        // contract's epoch-millis vocabulary (a pre-epoch clock reads
        // as 0, the same fallback `now_millis` takes).
        self.sink
            .list_recent()
            .into_iter()
            .map(|(id, modified)| {
                let millis = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0_u64, |since| {
                        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                    });
                (id, Timestamp(millis))
            })
            .collect()
    }
}

/// Replayed events must carry contiguous seqs from zero: an accepted
/// event's seq is the log length before it, so a gap or duplicate means
/// the log is corrupt or hand-edited — and the next append would collide
/// with a seq that is already live.
///
/// # Errors
///
/// [`SessionError::Persistence`] naming the first out-of-place event.
fn replay_is_contiguous(events: &[SessionEvent]) -> Result<(), SessionError> {
    for (index, event) in events.iter().enumerate() {
        let expected = u64::try_from(index).expect("index fits u64");
        if event.seq.0 != expected {
            return Err(SessionError::Persistence {
                detail: format!(
                    "corrupt log: event {index} carries seq {}, expected {expected} (contiguous from zero)",
                    event.seq.0
                ),
            });
        }
    }
    Ok(())
}

/// The durable-storage service value: what the persistence plugin
/// publishes and the session plugin consumes. Defined here because the
/// session crate owns the [`EventSink`] seam; backend crates only
/// construct it.
pub struct SessionPersistenceService {
    /// The sink every new session persists through.
    pub sink: Arc<dyn EventSink>,
}

impl std::fmt::Debug for SessionPersistenceService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionPersistenceService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for SessionPersistenceService {
    const NAME: &'static str =
        <prax_contract::service::SessionPersistence as cordis_core::Service>::NAME;
}

/// A once-initialized global in-memory sink for plugins that run without a
/// persistence backend (documented as volatile).
pub fn volatile_sink() -> Arc<dyn EventSink> {
    static SINK: OnceLock<Arc<InMemorySink>> = OnceLock::new();
    let concrete: Arc<InMemorySink> =
        Arc::clone(SINK.get_or_init(|| Arc::new(InMemorySink::new())));
    let sink: Arc<dyn EventSink> = concrete;
    sink
}
