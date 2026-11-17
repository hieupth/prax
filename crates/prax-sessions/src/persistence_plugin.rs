//! prax-session-persistence-jsonl — durable session storage.
//!
//! # What this crate is
//!
//! The persistence backend plugin for `prax_session`: one append-only
//! JSONL file per session under a data directory, an exclusive
//! cross-process write lease per log, `fsync` before every in-memory
//! commit, and torn-tail recovery on restart. With this plugin spawned
//! **before** `session` (and `session` left in its default durable mode),
//! sessions survive process restarts.
//!
//! # Reading order
//!
//! 1. `jsonl` — `JsonlSink`: lease, append+fsync, reload with torn-tail
//!    truncation, hard stop on middle corruption
//! 2. this module — `PersistencePlugin`: the Cordis wiring publishing the
//!    sink as the `prax/session-persistence` service
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::session::{SessionSeq, TurnId};
//! use prax_contract::session::{SessionEventData, Timestamp};
//! use prax_sessions::core::{EventSink, SessionCore, now_millis};
//! use prax_sessions::jsonl::JsonlSink;
//! use std::sync::Arc;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let dir = std::env::temp_dir().join(format!("prax-jsonl-tour-{}", std::process::id()));
//! let sink = Arc::new(JsonlSink::open(&dir)?);
//!
//! let first = SessionCore::new(sink);
//! let session = first.create(None, now_millis())?;
//! session.append(vec![SessionEventData::TurnStart { turn: TurnId(1) }], Timestamp(1))?;
//!
//! // "Restart": a fresh core over the same directory replays the log.
//! let restarted = SessionCore::new(first_sink_again(&dir)?);
//! let handle = restarted.open(&session.id())?;
//! assert_eq!(handle.seq(), SessionSeq(1), "the log survived");
//! # std::fs::remove_dir_all(&dir).ok();
//! # Ok(())
//! # }
//!
//! # fn first_sink_again(dir: &std::path::Path) -> Result<Arc<dyn EventSink>, Box<dyn std::error::Error>> {
//! #     Ok(Arc::new(JsonlSink::open(dir)?))
//! # }
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-session-persistence-jsonl
//! cargo clippy -p prax-session-persistence-jsonl --all-targets -- -D warnings
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use crate::core::{EventSink, SessionPersistenceService};
use cordis_core::{Context, Plugin};

/// Failure while opening the data directory.
#[derive(Debug, thiserror::Error)]
#[error("cannot open persistence directory: {0}")]
pub struct PersistenceOpenError(pub String);

impl From<std::io::Error> for PersistenceOpenError {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<crate::jsonl::JsonlError> for PersistenceOpenError {
    fn from(error: crate::jsonl::JsonlError) -> Self {
        Self(error.to_string())
    }
}

/// Cordis plugin opening a JSONL data directory and publishing the sink as
/// the `prax/session-persistence` service. The `session` plugin resolves
/// it when spawned after this one.
#[derive(Debug, Clone)]
pub struct PersistencePlugin {
    data_dir: PathBuf,
}

/// Prepared input: the opened sink, sealed before lifecycle admission.
pub struct PersistenceInput {
    sink: Arc<crate::jsonl::JsonlSink>,
}

impl std::fmt::Debug for PersistenceInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistenceInput")
            .field("sink", &self.sink)
            .finish()
    }
}

impl PersistencePlugin {
    /// Persist session logs under `data_dir`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }
}

/// Failure while publishing the persistence service.
#[derive(Debug, thiserror::Error)]
#[error("persistence plugin failed: {0}")]
pub struct PersistenceApplyError(pub String);

impl Plugin for PersistencePlugin {
    type Config = ();
    type Input = PersistenceInput;
    type PrepareError = PersistenceOpenError;
    type ApplyError = PersistenceApplyError;

    fn prepare(&self, _config: ()) -> Result<PersistenceInput, PersistenceOpenError> {
        Ok(PersistenceInput {
            sink: Arc::new(crate::jsonl::JsonlSink::open(self.data_dir.clone())?),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &PersistenceInput) -> Result<(), Self::ApplyError> {
        let concrete = Arc::clone(&input.sink);
        let sink: Arc<dyn EventSink> = concrete;
        let service = SessionPersistenceService { sink };
        let _publication = ctx
            .provide(Arc::new(service))
            .map_err(|error| PersistenceApplyError(error.to_string()))?;
        Ok(())
    }
}
