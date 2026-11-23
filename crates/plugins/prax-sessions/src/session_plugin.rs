//! prax-session — the sole owner of ordered session facts.
//!
//! # What this crate is
//!
//! The session log plugin: append-only event storage for agents, the one
//! place where conversation truth lives. Everything else (agent loop,
//! persistence backends, frontends) reads or writes through a
//! [`SessionHandle`](crate::core::SessionHandle).
//!
//! Guarantees, in one breath:
//!
//! - **append-only, batch-atomic**: a batch either fully commits with
//!   contiguous seq numbers or changes nothing;
//! - **reentrancy-refusing**: an observer notified during publish cannot
//!   append to the same session on the same thread;
//! - **truth ≠ view**: the durable log is never rewritten; the
//!   model-visible surface is a fold (`projection`);
//! - **pluggable durability**: storage goes through an [`EventSink`]
//!   (in-memory default; the JSONL backend plugin supplies durable
//!   storage with fsync barriers and torn-tail recovery).
//!
//! # Reading order
//!
//! 1. `core` — `SessionCore` (the published service), `SessionHandle`,
//!    `EventSink`, the error taxonomy
//! 2. `wire` — the JSONL line format and the DSH-style event tags
//! 3. `projection` — folding the log into model-visible messages
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::session::{SessionSeq, TurnId};
//! use prax_contract::llm::{ContentBlock, RequestMessage};
//! use prax_contract::session::{DerivedSurface, SessionEventData, SurfaceOp};
//! use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
//! use std::sync::Arc;
//!
//! let core = SessionCore::new(Arc::new(InMemorySink::new()));
//! let session = core.create(None, now_millis()).expect("creates");
//! let committed = session
//!     .append(
//!         vec![
//!             SessionEventData::UserMessage {
//!                 message: RequestMessage::User {
//!                     content: vec![ContentBlock::Text { text: "hi".to_owned() }],
//!                 },
//!                 surface: DerivedSurface { op: SurfaceOp::Append, source_event_seqs: vec![] },
//!             },
//!             SessionEventData::TurnStart { turn: TurnId(1) },
//!         ],
//!         now_millis(),
//!     )
//!     .expect("batch commits atomically");
//! assert_eq!(committed[0].seq, SessionSeq(0), "seq assigned by contiguity");
//! assert_eq!(committed[1].seq, SessionSeq(1));
//! assert_eq!(session.projection().messages.len(), 1, "user message is visible");
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-session
//! cargo clippy -p prax-session --all-targets -- -D warnings
//! cargo doc -p prax-session --no-deps --open
//! ```
//!
//! Ported from DSH `packages/core/session` (checkout `39163dd30f`); see
//! `PORTING.md` for the behavior mapping and deliberate differences.

use std::convert::Infallible;
use std::sync::Arc;

use crate::core::{EventSink, SessionCore, SessionPersistenceService};
use cordis_core::{Context, Plugin};

/// How the session plugin obtains storage.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum StorageMode {
    /// Resolve the `prax/session-persistence` service from the context;
    /// refuse to boot when absent (fail-closed: no silent volatility).
    #[default]
    Durable,
    /// Use an explicitly injected sink (tests, special compositions).
    Injected(Arc<dyn EventSink>),
    /// Volatile in-memory storage, explicitly chosen (lost on exit).
    Volatile,
}

impl std::fmt::Debug for StorageMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Durable => f.write_str("Durable"),
            Self::Injected(_) => f.write_str("Injected(..)"),
            Self::Volatile => f.write_str("Volatile"),
        }
    }
}

/// Cordis plugin publishing the [`SessionCore`] under the
/// `prax/session-store` slot. Spawn a persistence plugin **before** this one
/// when using [`StorageMode::Durable`].
#[derive(Debug, Clone, Default)]
pub struct SessionPlugin {
    mode: StorageMode,
}

/// Prepared input: the sink, sealed before lifecycle admission.
pub struct SessionInput {
    sink: Arc<dyn EventSink>,
}

impl std::fmt::Debug for SessionInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInput").finish_non_exhaustive()
    }
}

impl SessionPlugin {
    /// Durable storage resolved from the persistence service.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Storage from an explicitly injected sink.
    #[must_use]
    pub fn with_sink(sink: Arc<dyn EventSink>) -> Self {
        Self {
            mode: StorageMode::Injected(sink),
        }
    }

    /// Volatile in-memory storage (lost on exit). Explicit opt-in.
    #[must_use]
    pub fn volatile() -> Self {
        Self {
            mode: StorageMode::Volatile,
        }
    }
}

/// Failure while publishing the session service.
#[derive(Debug, thiserror::Error)]
#[error("session plugin failed: {0}")]
pub struct SessionPluginError(pub String);

impl Plugin for SessionPlugin {
    type Config = ();
    type Input = SessionInput;
    type PrepareError = Infallible;
    type ApplyError = SessionPluginError;

    fn prepare(&self, (): ()) -> Result<SessionInput, Infallible> {
        // Durable mode resolves its sink at apply time, when the
        // persistence service is live; prepare only seals a placeholder.
        let sink = match &self.mode {
            StorageMode::Injected(sink) => Arc::clone(sink),
            _ => crate::core::volatile_sink(),
        };
        Ok(SessionInput { sink })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; service resolution is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &SessionInput) -> Result<(), Self::ApplyError> {
        let sink = match &self.mode {
            StorageMode::Durable => {
                let persistence = ctx
                    .try_service::<SessionPersistenceService>()
                    .map_err(|error| SessionPluginError(format!("durable storage requested but no persistence service is published: {error}")))?;
                Arc::clone(&persistence.sink)
            }
            StorageMode::Injected(sink) => Arc::clone(sink),
            StorageMode::Volatile => Arc::clone(&input.sink),
        };
        // Published ONLY as the contract slot (`prax/session-store`): a
        // second publication of the concrete type under the same name
        // would be a duplicate, and every consumer resolves the slot.
        let slot = prax_contract::session::SessionStoreSlot {
            store: Arc::new(SessionCore::new(sink)),
        };
        let _publication = ctx
            .provide(Arc::new(slot))
            .map_err(|error| SessionPluginError(error.to_string()))?;
        Ok(())
    }
}
