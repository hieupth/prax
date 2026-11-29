//! prax-compaction — `/compact` for prax: shrink what the model
//! sees, never the truth.
//!
//! # What this crate is
//!
//! The compaction engine. When a session's token usage approaches the
//! configured threshold (or the operator asks), it produces a
//! **structured summary** of everything before the cutoff and records a
//! `Compaction` marker in the session log. Two invariants hold:
//!
//! - **the log is never rewritten** — compaction is an event; the
//!   original facts stay exactly as committed;
//! - **the projection changes, the truth doesn't** — after a marker,
//!   the model-visible surface is `[summary] + [events after the
//!   cutoff]`; replaying the log reproduces the same projection
//!   deterministically.
//!
//! Old tool results are pruned from the surface (durable originals
//! stay). Compaction may only land at a **safe boundary** — between
//! steps, never while a tool call is awaiting settlement.
//!
//! The composition root constructs [`CompactionService::new`] over the
//! summarizer and trigger policy it owns and hands the resulting
//! compactor (a [`Compactor`] trait object) to whoever drives turns.
//!
//! The compaction-aware projection fold lives in ONE place:
//! `prax_sessions::projection::fold` — on a marker it drops the
//! summarized prefix and injects the summary as the model-visible
//! system message. This crate has no fold of its own.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-compaction
//! cargo clippy -p prax-compaction --all-targets -- -D warnings
//! ```

pub mod compact;
