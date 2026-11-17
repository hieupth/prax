//! Prax core contracts — the shared vocabulary of the agent harness.
//!
//! # What this crate is
//!
//! A box of **blueprints**: data types, error kinds, and service names that
//! every other part of the system speaks. It deliberately contains **no
//! running code** — no HTTP, no processes, no files, no model calls. Think of
//! it as a dictionary plus grammar: it defines what a sentence *may* look
//! like, never what happens when you say one. Behavior lives in plugin
//! crates (not written yet); a Host crate composes those plugins.
//!
//! Because the types are the product, everything here is plain data that
//! round-trips through JSON: if you can construct it, you can serialize it,
//! store it, and read it back losslessly.
//!
//! # Reading order
//!
//! 1. [`id`] — the nouns: who and what (`SessionId`, `TurnId`, …)
//! 2. [`error`] — what can go wrong, and how external effects settle
//!    ([`EffectStatus`](error::EffectStatus) is the heart: an operation was
//!    either never started, settled, or its outcome is *unknown* — never
//!    silently "probably fine")
//! 3. [`session`] — the durable event log: one header, then an ordered,
//!    gap-free list of [`SessionEvent`](session::SessionEvent)s
//! 4. [`llm`] — one model request and the chunks that stream back
//! 5. [`tool`] — one batch of validated tool calls and how each settles
//! 6. [`orchestration`] — how subagents and workflows stop
//! 7. [`service`] — the 22 typed Cordis service names plugins rendezvous by
//!
//! # Quick tour
//!
//! Build a two-event slice of a session log and put it on the wire:
//!
//! ```
//! use prax_contract::id::{SessionId, SessionSeq, TurnId};
//! use prax_contract::session::{
//!     SessionEventData, SessionEvent, SessionHeader, Timestamp, SESSION_FORMAT_VERSION,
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
pub mod compaction;
pub mod error;
pub mod id;
pub mod llm;
pub mod orchestration;
pub mod service;
pub mod session;
pub mod terminal;
pub mod tool;
pub mod wire;
