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

use std::sync::Arc;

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

/// The publishable wrapper for an [`EffectLedger`] under the legacy
/// rendezvous `prax/checkpoint-policy` (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does). The checkpoint plugin
/// publishes ONLY this slot — the concrete engine is not a publication;
/// effectful tools resolve it and see only the trait.
pub struct EffectLedgerSlot {
    /// The ledger implementation.
    pub ledger: Arc<dyn EffectLedger>,
}

impl std::fmt::Debug for EffectLedgerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectLedgerSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for EffectLedgerSlot {
    const NAME: &'static str = <crate::service::CheckpointPolicy as cordis_core::Service>::NAME;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::session::SessionId;

    /// A fake ledger: proves ANY type satisfying [`EffectLedger`] wraps
    /// into the publication slot and takes the whole transaction through
    /// the seam — a tool settles effects without naming the checkpoint
    /// plugin's concrete service. Every settlement lands in `settled`,
    /// which the test keeps a handle on.
    struct FakeLedger {
        settled: Arc<std::sync::Mutex<Vec<EffectStatus>>>,
    }

    impl EffectLedger for FakeLedger {
        fn begin_effect(
            &self,
            session: &SessionId,
            _input_hash: &str,
            _actor: PrincipalId,
            _policy: PolicyRef,
            _parent: (AgentId, SessionId),
            _before: Option<&FileSnapshot>,
            _now: Timestamp,
        ) -> Result<EffectPermit, String> {
            Ok(EffectPermit {
                operation: OperationId(session.0),
                session: session.clone(),
            })
        }

        fn mark_dispatched(&self, _permit: &EffectPermit, _now: Timestamp) -> Result<(), String> {
            Ok(())
        }

        fn settle(
            &self,
            _permit: &EffectPermit,
            status: EffectStatus,
            _now: Timestamp,
        ) -> Result<(), String> {
            self.settled.lock().expect("fake ledger lock").push(status);
            Ok(())
        }
    }

    #[test]
    fn a_fake_impl_satisfies_the_seam_and_wraps_into_the_slot() {
        let settled: Arc<std::sync::Mutex<Vec<EffectStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let slot = EffectLedgerSlot {
            ledger: Arc::new(FakeLedger {
                settled: Arc::clone(&settled),
            }),
        };
        let session = SessionId(uuid::Uuid::new_v4());
        let permit = slot
            .ledger
            .begin_effect(
                &session,
                "hash",
                PrincipalId("agent".to_owned()),
                PolicyRef("builtin/run".to_owned()),
                (AgentId(session.0), session.clone()),
                None,
                Timestamp(0),
            )
            .expect("the fake opens the transaction through the seam");
        assert_eq!(permit.operation, OperationId(session.0));
        slot.ledger
            .mark_dispatched(&permit, Timestamp(1))
            .expect("the fake marks dispatch through the seam");
        let status = EffectStatus::Failed {
            error: Error::Timeout {
                after: std::time::Duration::from_secs(1),
            },
        };
        slot.ledger
            .settle(&permit, status.clone(), Timestamp(2))
            .expect("the fake settles through the seam");
        assert_eq!(
            *settled.lock().expect("fake ledger lock"),
            vec![status],
            "the settlement reached the fake through the slot"
        );
        assert_eq!(
            <EffectLedgerSlot as cordis_core::Service>::NAME,
            <crate::service::CheckpointPolicy as cordis_core::Service>::NAME,
            "the slot publishes under the plugin's legacy rendezvous name"
        );
    }
}
