//! prax-compaction — `/compact` for prax: shrink what the model
//! sees, never the truth.
//!
//! # What this crate is
//!
//! The compaction plugin. When a session's token usage approaches the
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
//! # Reading order
//!
//! 1. [`compact`] — `CompactionService`, thresholds, the marker,
//!    the summary seam
//! 2. [`project`] — the compacting projection fold
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-compaction
//! cargo clippy -p prax-compaction --all-targets -- -D warnings
//! ```

pub mod compact;
pub mod project;
