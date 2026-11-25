//! prax-sessions — the event ledger: [`SessionCore`], the JSONL sink with
//! its cross-process lease, the checkpoint effect ledger, and the wire
//! codec. One crate because they share one aggregate (the session
//! event log) and depend on nothing else in the plugin set.
//!
//! # What this crate is
//!
//! - `core`: `SessionCore`, `SessionHandle` (batch-atomic appends,
//!   transient delta feed), `EventSink`
//! - `wire`: the DSH wire-tag codec (`to_line`/`from_line`)
//! - `projection`: the model-visible fold of committed history
//!   (compaction-aware: a marker swaps the summarized prefix for the
//!   summary)
//! - `jsonl`: the JSONL persistence sink with cross-process write
//!   lease and torn-tail tolerance
//! - `checkpoint`: the effect transaction ledger
//!   (intent → dispatched → settled)
//! - [`session_plugin`] / [`persistence_plugin`] /
//!   [`checkpoint_plugin`]: the Cordis wrappers
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-sessions
//! cargo clippy -p prax-sessions --all-targets -- -D warnings
//! ```

pub mod checkpoint;
pub mod checkpoint_plugin;
pub mod core;
pub mod jsonl;
pub mod persistence_plugin;
pub mod projection;
pub mod session_plugin;
/// The wire codec moved to the contract layer (the format vocabulary is
/// shared infrastructure, not a sessions-plugin detail); re-exported so
/// the crate's public surface keeps its shape.
pub use prax_contract::wire;

// Ergonomic re-exports for the crate's backbone types.
pub use checkpoint_plugin::CheckpointPolicyPlugin;
pub use core::{EventSink, InMemorySink, SessionCore, SessionError, SessionHandle};
pub use jsonl::list_recent_sessions;
pub use persistence_plugin::PersistencePlugin;
pub use session_plugin::SessionPlugin;
pub use wire::{from_line, to_line};
