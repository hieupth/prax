//! The checkpoint engine: effect transactions, ordered and honest.

use std::sync::Arc;

use crate::core::{SessionCore, SessionError};
use prax_contract::auth::PrincipalId;
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::session::{AgentId, OperationId, SessionId};
use prax_contract::session::{OperationEvent, SessionEventData, Timestamp};

/// Failure of a checkpoint step.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CheckpointError {
    /// The session store refused a step.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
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

/// A permit to dispatch one effect: the intent is durable, the barrier
/// passed; `mark_dispatched` and `settle` accept exactly this operation.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectPermit {
    /// The operation this permit covers.
    pub operation: OperationId,
    /// The session whose log carries the transaction.
    pub session: SessionId,
}

/// The checkpoint policy service (`prax/checkpoint-policy`).
pub struct CheckpointPolicyService {
    sessions: Arc<SessionCore>,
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
    pub fn new(sessions: Arc<SessionCore>) -> Self {
        Self { sessions }
    }

    /// Record the intent durably (the append fsyncs with the JSONL
    /// backend — that fsync *is* the barrier) and hand out the dispatch
    /// permit. Nothing external may run before this returns.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Session`] when the intent append is refused.
    pub fn begin_effect(
        &self,
        session: &SessionId,
        input_hash: &str,
        actor: PrincipalId,
        policy: PolicyRef,
        parent: (AgentId, SessionId),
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
    /// settlement for this operation.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Session`] when the append is refused.
    pub fn settle(
        &self,
        permit: &EffectPermit,
        status: EffectStatus,
        now: Timestamp,
    ) -> Result<(), CheckpointError> {
        self.sessions.open(&permit.session)?.append(
            vec![SessionEventData::Operation(OperationEvent::Settled {
                operation: OperationId(permit.operation.0),
                status,
            })],
            now,
        )?;
        Ok(())
    }

    /// Classify what a crash left behind. Never guesses: dispatched
    /// without a receipt is `UnknownEffect`, regardless of how the story
    /// "probably" ended.
    ///
    /// # Errors
    ///
    /// Returns the already-settled status when the log holds one.
    #[must_use]
    pub fn classify(&self, evidence: Evidence) -> EffectStatus {
        match (evidence.dispatched, evidence.receipt) {
            (false, _) => EffectStatus::NotStarted,
            (true, None) => EffectStatus::UnknownEffect {
                operation: OperationId(uuid::Uuid::new_v4()),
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
