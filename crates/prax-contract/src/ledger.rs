//! The effect-ledger seam (published under the legacy rendezvous
//! `prax/checkpoint-policy`): the transaction every
//! external effect settles through, as the CONTRACT sees it — durable
//! intent, dispatch marker, one terminal settlement.
//!
//! The ledger itself (the session log the checkpoint engine appends to)
//! lives in the sessions plugin, not here. The effectful built-in tools
//! (`builtin/run`, `write`, `edit`) consume THIS seam, so a second ledger
//! implementation drops in without touching a tool, and no tool depends
//! on the checkpoint plugin. The permit lives here because it crosses
//! the seam: the ledger hands it out and takes it back.
//!
//! Refusals are the ledger's own words: the consumer settles by STEP (a
//! refused open is a failure where nothing ran; a refused settlement is
//! an unknown effect), never by error kind, so the contract carries the
//! message and the ledger keeps its error taxonomy.

use crate::auth::PrincipalId;
use crate::error::{EffectStatus, PolicyRef};
use crate::session::{AgentId, FileSnapshot, OperationId, SessionId, Timestamp};

/// A permit to dispatch one effect: the intent is durable, the barrier
/// passed; `mark_dispatched` and `settle` accept exactly this operation.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectPermit {
    /// The operation this permit covers.
    pub operation: OperationId,
    /// The session whose log carries the transaction.
    pub session: SessionId,
}

/// The effect-ledger seam: one transaction per external effect — the
/// intent before anything external, the dispatch marker right before
/// the call, and exactly one terminal settlement after it.
pub trait EffectLedger: Send + Sync {
    /// Record the intent durably and hand out the dispatch permit.
    /// Nothing external may run before this returns. A file write/edit
    /// passes the file's state BEFORE the mutation in `before`, recorded
    /// ON the intent so a rewind can restore it; every other effect
    /// passes `None`.
    ///
    /// # Errors
    ///
    /// The ledger's refusal, in its own words; nothing was dispatched,
    /// so the caller settles the call as a plain failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "each parameter is one fact the durable intent must \
                  record; grouping them would trade the flat seam \
                  signature for a wrapper type with one construction site"
    )]
    fn begin_effect(
        &self,
        session: &SessionId,
        input_hash: &str,
        actor: PrincipalId,
        policy: PolicyRef,
        parent: (AgentId, SessionId),
        before: Option<&FileSnapshot>,
        now: Timestamp,
    ) -> Result<EffectPermit, String>;

    /// Mark the effect dispatched. Call exactly once, right before the
    /// external call.
    ///
    /// # Errors
    ///
    /// The ledger's refusal, in its own words; the dispatch has not
    /// happened yet, so the caller settles the call as a plain failure.
    fn mark_dispatched(&self, permit: &EffectPermit, now: Timestamp) -> Result<(), String>;

    /// Settle the effect with its observed status — the one terminal
    /// settlement for this operation; a second settlement is refused.
    ///
    /// # Errors
    ///
    /// The ledger's refusal, in its own words. The effect already ran,
    /// so the caller settles the call as an unknown effect — never as
    /// a known outcome.
    fn settle(
        &self,
        permit: &EffectPermit,
        status: EffectStatus,
        now: Timestamp,
    ) -> Result<(), String>;
}
