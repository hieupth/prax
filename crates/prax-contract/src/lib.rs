//! Prax core contracts — the shared vocabulary of the agent harness.
//!
//! # What this crate is
//!
//! A box of **blueprints**: data types, error kinds, and service names that
//! every other part of the system speaks. It deliberately contains **no
//! running code** — no HTTP, no processes, no files, no model calls. Think of
//! it as a dictionary plus grammar: it defines what a sentence *may* look
//! like, never what happens when you say one. Behavior lives in plugin
//! crates; a Host crate composes those plugins.
//!
//! Because the types are the product, everything here is plain data that
//! round-trips through JSON: if you can construct it, you can serialize it,
//! store it, and read it back losslessly.
//!
//! # Reading order — by domain, along the life of one command
//!
//! 1. [`auth`] — the edge: who is asking, what scope the command may touch,
//!    and whether this exact ask arrived before
//! 2. [`session`] — the durable ledger: agent → session log → gap-free event
//!    cursor, turns/steps/attempts inside it, the external-effect ledger,
//!    and the compaction seam; the session-store, agent-registry, and
//!    compactor seams frontends rendezvous by
//! 3. [`llm`] — one model request, the chunks that stream back, and the
//!    provider-side correlation id
//! 4. [`tool`] — the tool registry and executor boundary: a batch of
//!    validated calls, how each settles, and the frozen registration
//!    generation
//! 5. [`approval`] — the human-decision seam: an `ask` verdict bound to one
//!    operation, decided at most once
//! 6. [`orchestration`] — subagents and workflows: how children spawn and
//!    stop
//! 7. [`terminal`] — the terminal-executor seam plugins rendezvous by
//! 8. [`prompt`] — the system-prompt seam the agent loop rendezvouses by
//! 9. [`turn`] — the driver seam the frontends drive turns through:
//!    run, resume, cancel, and what a turn reports
//! 10. [`ledger`] — the effect-ledger seam: the intent → dispatch →
//!     settlement transaction every external effect settles through
//! 11. [`sandbox`] — the sandbox-preflight seam every command answers
//!     before it dispatches
//!
//! Technical modules beside the domains: [`error`] (the one stable error
//! taxonomy and how effects settle — [`EffectStatus`](error::EffectStatus)
//! is the heart: never started, settled, or *unknown*, never silently
//! "probably fine"), [`service`] (the 23 typed Cordis service names),
//! [`text`] (the plain text utilities plugins share), and [`wire`] (the
//! one-JSON-object-per-line log format).
//!
//! # Quick tour
//!
//! Build a two-event slice of a session log and put it on the wire:
//!
//! ```
//! use prax_contract::session::{
//!     SessionEventData, SessionEvent, SessionHeader, SessionId, SessionSeq, Timestamp, TurnId,
//!     SESSION_FORMAT_VERSION,
//! };
//!
//! let header = SessionHeader {
//!     version: SESSION_FORMAT_VERSION,
//!     id: SessionId(uuid::Uuid::new_v4()),
//!     created_at: Timestamp(1_700_000_000_000),
//!     parent_session: None,
//! };
//! let turn_starts = SessionEvent {
//!     seq: SessionSeq(0),
//!     time: header.created_at,
//!     data: SessionEventData::TurnStart { turn: TurnId(1) },
//! };
//!
//! let wire = serde_json::to_string(&turn_starts).expect("data serializes");
//! let back: SessionEvent = serde_json::from_str(&wire).expect("and reads back");
//! assert_eq!(back, turn_starts);
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-contract        # unit tests + the doc tests above
//! cargo clippy -p prax-contract --all-targets -- -D warnings
//! cargo doc -p prax-contract --no-deps --open
//! ```
//!
//! Every public item is documented; every example in the docs is a test.
//!
//! [`Service`]: cordis_core::Service

pub mod approval;
pub mod auth;
pub mod background;
pub mod error;
pub mod ledger;
pub mod llm;
pub mod orchestration;
pub mod prompt;
pub mod sandbox;
pub mod service;
pub mod session;
pub mod terminal;
pub mod text;
pub mod tool;
pub mod turn;
pub mod wire;
