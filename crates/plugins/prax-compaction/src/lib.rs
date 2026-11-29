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
//! 2. this module — the Cordis wiring: the engine published under the
//!    CONTRACT slot `prax/compactor`, which the agent loop resolves at
//!    the turn boundary (auto-compaction) and a frontend resolves for
//!    manual `/compact`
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

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::session::Compactor;
use prax_contract::session::CompactorSlot;
use prax_contract::session::Summarizer;

pub mod compact;

use crate::compact::{CompactionPolicy, CompactionService};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("compaction plugin failed: {0}")]
pub struct CompactionPluginError(pub String);

/// Cordis plugin publishing the compactor under the `prax/compactor`
/// slot. The host owns the model route, so it supplies the summarizer
/// (and the trigger policy) by constructor; the plugin seals the engine
/// before admission and publishes it. The agent loop's driver resolves
/// the slot LIVE at the turn boundary, so spawn order does not matter.
#[derive(Clone)]
pub struct CompactionPlugin {
    summarizer: Arc<dyn Summarizer>,
    policy: CompactionPolicy,
}

/// Prepared input: the sealed engine.
#[derive(Debug)]
pub struct CompactionInput {
    service: Arc<CompactionService>,
}

impl std::fmt::Debug for CompactionPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompactionPlugin")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl CompactionPlugin {
    /// Publish a compactor that summarizes through `summarizer` and
    /// triggers per `policy`.
    #[must_use]
    pub fn new(summarizer: Arc<dyn Summarizer>, policy: CompactionPolicy) -> Self {
        Self { summarizer, policy }
    }
}

impl Plugin for CompactionPlugin {
    type Config = ();
    type Input = CompactionInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = CompactionPluginError;

    fn prepare(&self, (): ()) -> Result<CompactionInput, std::convert::Infallible> {
        Ok(CompactionInput {
            service: Arc::new(CompactionService::new(
                Arc::clone(&self.summarizer),
                self.policy,
            )),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &CompactionInput) -> Result<(), Self::ApplyError> {
        // The CONTRACT slot goes into the rendezvous (`prax/compactor`):
        // the gateway resolves `CompactorSlot` and sees only the trait —
        // never this crate's concrete engine. Move-and-coerce: `Arc::clone`
        // would infer T before the unsizing coercion and fail to typecheck.
        let compactor = Arc::clone(&input.service);
        let compactor: Arc<dyn Compactor> = compactor;
        let _publication = ctx
            .provide(Arc::new(CompactorSlot { compactor }))
            .map_err(|error| CompactionPluginError(error.to_string()))?;
        Ok(())
    }
}
