//! The checkpoint engine: effect transactions, ordered and honest.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crate::core::SessionError;
use prax_contract::auth::PrincipalId;
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::session::{AgentId, FileSnapshot, OperationId, SessionId};
use prax_contract::session::{OperationEvent, SessionEventData, SessionStore, Timestamp};

/// Failure of a checkpoint step.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CheckpointError {
    /// The session store refused a step.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
    /// The operation already has its one terminal settlement — the first
    /// status stands and no second one may be recorded.
    #[error("operation {} is already settled; a settlement is terminal", operation.0)]
    AlreadySettled {
        /// The operation that may not settle twice.
        operation: OperationId,
    },
}

/// What a restart observed about one in-flight effect.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// Whether the dispatched marker was committed before the crash.
    pub dispatched: bool,
    /// The observed receipt, when one exists.
    pub receipt: Option<Receipt>,
}

impl Evidence {
    /// Whether this evidence leaves the effect uncertain (dispatched,
    /// never settled).
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        self.dispatched && self.receipt.is_none()
    }
}

/// The permit is contract-owned (the effect-ledger seam hands it out
/// and takes it back); re-exported so existing paths keep working.
pub use prax_contract::ledger::EffectPermit;

/// The checkpoint policy service (`prax/checkpoint-policy`).
pub struct CheckpointPolicyService {
    sessions: Arc<dyn SessionStore>,
    /// Operations settled through this service, so a concurrent second
    /// `settle` of one operation is refused atomically with the check (the
    /// replayed-log scan covers operations settled by an earlier process;
    /// the JSONL write lease excludes a settlement by another live
    /// process).
    settled: Mutex<BTreeSet<uuid::Uuid>>,
}

impl std::fmt::Debug for CheckpointPolicyService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointPolicyService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for CheckpointPolicyService {
    const NAME: &'static str =
        <prax_contract::service::CheckpointPolicy as cordis_core::Service>::NAME;
}

impl CheckpointPolicyService {
    /// Build over the session core.
    #[must_use]
    pub fn new(sessions: Arc<dyn SessionStore>) -> Self {
        Self {
            sessions,
            settled: Mutex::new(BTreeSet::new()),
        }
    }

    /// Record the intent durably (the append fsyncs with the JSONL
    /// backend — that fsync *is* the barrier) and hand out the dispatch
    /// permit. Nothing external may run before this returns. A file
    /// write/edit passes the file's state BEFORE the mutation in `before`
    /// (recorded ON the intent, for rewind); every other effect passes
    /// `None`.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Session`] when the intent append is refused.
    #[expect(
        clippy::too_many_arguments,
        reason = "each parameter is one fact the durable intent must \
                  record; it mirrors the `EffectLedger` seam signature"
    )]
    pub fn begin_effect(
        &self,
        session: &SessionId,
        input_hash: &str,
        actor: PrincipalId,
        policy: PolicyRef,
        parent: (AgentId, SessionId),
        before: Option<&FileSnapshot>,
        now: Timestamp,
    ) -> Result<EffectPermit, CheckpointError> {
        let operation = OperationId(uuid::Uuid::new_v4());
        self.sessions.open(session)?.append(
            vec![SessionEventData::Operation(OperationEvent::Intent {
                operation: OperationId(operation.0),
                input_hash: input_hash.to_owned(),
                actor,
                policy,
                parent,
                before: before.cloned(),
            })],
            now,
        )?;
        Ok(EffectPermit {
            operation,
            session: SessionId(session.0),
        })
    }

    /// Mark the effect dispatched. Call exactly once, right before the
    /// external call.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Session`] when the append is refused.
    pub fn mark_dispatched(
        &self,
        permit: &EffectPermit,
        now: Timestamp,
    ) -> Result<(), CheckpointError> {
        self.sessions.open(&permit.session)?.append(
            vec![SessionEventData::Operation(OperationEvent::Dispatched {
                operation: OperationId(permit.operation.0),
            })],
            now,
        )?;
        Ok(())
    }

    /// Settle the effect with its observed status — the one terminal
    /// settlement for this operation. A second settlement is refused: one
    /// already recorded by this service (including a concurrent call) or
    /// one replayed from the log after a restart means the first status
    /// stands.
    ///
    /// # Panics
    ///
    /// Panics if the checkpoint settled-set lock is poisoned.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::AlreadySettled`] when the operation is settled
    /// already; [`CheckpointError::Session`] when the append is refused.
    pub fn settle(
        &self,
        permit: &EffectPermit,
        status: EffectStatus,
        now: Timestamp,
    ) -> Result<(), CheckpointError> {
        let handle = self.sessions.open(&permit.session)?;
        let mut settled = self
            .settled
            .lock()
            .expect("checkpoint settled set poisoned");
        if settled.contains(&permit.operation.0) || handle.is_settled(&permit.operation) {
            return Err(CheckpointError::AlreadySettled {
                operation: OperationId(permit.operation.0),
            });
        }
        handle.append(
            vec![SessionEventData::Operation(OperationEvent::Settled {
                operation: OperationId(permit.operation.0),
                status,
            })],
            now,
        )?;
        settled.insert(permit.operation.0);
        Ok(())
    }

    /// Classify what a crash left behind, naming `operation` — the
    /// operation the evidence is about. Never guesses: dispatched without
    /// a receipt is `UnknownEffect` for THAT operation, regardless of how
    /// the story "probably" ended. (The operation is a parameter now: the
    /// old no-id signature fabricated a random `OperationId` into the
    /// status, an identity no log and no ledger ever minted.)
    ///
    /// # Errors
    ///
    /// Returns the already-settled status when the log holds one.
    #[must_use]
    pub fn classify(&self, operation: OperationId, evidence: Evidence) -> EffectStatus {
        match (evidence.dispatched, evidence.receipt) {
            (false, _) => EffectStatus::NotStarted,
            (true, None) => EffectStatus::UnknownEffect {
                operation,
                last_observed: None,
            },
            (true, Some(receipt)) => EffectStatus::Succeeded { receipt },
        }
    }

    /// The `UnknownEffect` an operation's evidence implies (the
    /// evidence-aware sibling of [`classify`](Self::classify)).
    #[must_use]
    pub fn unknown_for(operation: OperationId, evidence: &Evidence) -> EffectStatus {
        EffectStatus::UnknownEffect {
            operation,
            last_observed: evidence.receipt.clone(),
        }
    }

    /// Wrap an error into a settled failure for a permit.
    #[must_use]
    pub fn failed_status(error: Error) -> EffectStatus {
        EffectStatus::Failed { error }
    }
}

/// The same engine through the CONTRACT seam: effectful tools settle
/// their transactions through `EffectLedger` and never name this crate.
/// Every method forwards to its inherent sibling (inherent methods win
/// name resolution, so the forwarding cannot recurse); the ledger's own
/// error taxonomy stays here — the seam carries the refusal's words.
impl prax_contract::ledger::EffectLedger for CheckpointPolicyService {
    fn begin_effect(
        &self,
        session: &SessionId,
        input_hash: &str,
        actor: PrincipalId,
        policy: PolicyRef,
        parent: (AgentId, SessionId),
        before: Option<&FileSnapshot>,
        now: Timestamp,
    ) -> std::result::Result<EffectPermit, String> {
        self.begin_effect(session, input_hash, actor, policy, parent, before, now)
            .map_err(|error| error.to_string())
    }

    fn mark_dispatched(
        &self,
        permit: &EffectPermit,
        now: Timestamp,
    ) -> std::result::Result<(), String> {
        self.mark_dispatched(permit, now)
            .map_err(|error| error.to_string())
    }

    fn settle(
        &self,
        permit: &EffectPermit,
        status: EffectStatus,
        now: Timestamp,
    ) -> std::result::Result<(), String> {
        self.settle(permit, status, now)
            .map_err(|error| error.to_string())
    }
}
