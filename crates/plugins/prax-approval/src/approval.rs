//! The approval engine: durable requests, exactly-once decisions,
//! dispatch-time rechecks.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use prax_contract::approval::ApprovalId;
use prax_contract::auth::PrincipalId;
use prax_contract::error::{SafeString, Scope};
use prax_contract::session::SessionId;
use prax_contract::session::{ApprovalEvent, ApprovalOutcome, SessionEventData, Timestamp};
use prax_sessions::core::{SessionCore, SessionError};

/// Failure of an approval operation.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ApprovalError {
    /// The session store refused the audit append.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
}

/// The decision vocabulary is contract-owned (the approval-decider
/// seam shares it); re-exported so existing paths keep working.
pub use prax_contract::approval::Decision;

/// What a `decide` call produced.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecisionOutcome {
    /// This call made the terminal decision.
    Decided {
        /// The outcome now durably recorded.
        outcome: ApprovalOutcome,
    },
    /// A decision already existed; this call changed nothing.
    AlreadyDecided {
        /// The terminal outcome that was already in force.
        outcome: ApprovalOutcome,
    },
}

/// A pending (or terminal) request as the executor sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// The approval identity.
    pub approval: ApprovalId,
    /// The exact operation hash this request is bound to.
    pub operation_hash: String,
    /// When the request expires; expiry is deny.
    pub expires_at: Timestamp,
}

/// The request an approver evaluates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Who is asking for the effect.
    pub principal: PrincipalId,
    /// Hash of the exact operation payload.
    pub operation_hash: String,
    /// Human-readable summary of what will happen.
    pub summary: String,
    /// How long the request stays answerable, in milliseconds.
    pub expires_after_ms: u64,
}

/// The dispatch-time recheck verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Recheck {
    /// A terminal allow for this exact payload, unexpired: dispatch.
    Allow,
    /// Terminal deny (rejection, expiry, or cancellation).
    Deny,
    /// No decision yet.
    Pending,
    /// Unknown approval id.
    Unknown,
    /// The decision was for a different payload.
    HashMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    operation_hash: String,
    expires_at: Timestamp,
    outcome: Option<ApprovalOutcome>,
}

/// The approval service (`prax/approval`).
pub struct ApprovalService {
    sessions: Arc<SessionCore>,
    records: Mutex<BTreeMap<String, Record>>,
}

impl std::fmt::Debug for ApprovalService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ApprovalService {
    const NAME: &'static str = <prax_contract::service::Approval as cordis_core::Service>::NAME;
}

impl ApprovalService {
    /// Build over the session core (audit trail).
    #[must_use]
    pub fn new(sessions: Arc<SessionCore>) -> Self {
        Self {
            sessions,
            records: Mutex::new(BTreeMap::new()),
        }
    }

    /// Record a request durably and return its pending handle. The audit
    /// append happens **before** the record becomes visible to deciders —
    /// a crash after the append leaves an auditable pending request, not a
    /// ghost.
    ///
    /// # Errors
    ///
    /// [`ApprovalError::Session`] when the audit append is refused.
    ///
    /// # Panics
    ///
    /// Panics if the records lock is poisoned.
    pub fn request(
        &self,
        session: &SessionId,
        request: ApprovalRequest,
        now: Timestamp,
    ) -> Result<PendingApproval, ApprovalError> {
        let approval_value = uuid::Uuid::new_v4();
        let approval = ApprovalId(approval_value);
        let expires_at = Timestamp(now.0.saturating_add(request.expires_after_ms));
        let scope = Scope(request.summary.clone());
        self.sessions.open(session)?.append(
            vec![SessionEventData::Approval(ApprovalEvent::Requested {
                approval: ApprovalId(approval.0),
                operation_hash: request.operation_hash.clone(),
                principal: request.principal.clone(),
                scope,
                expires_at,
            })],
            now,
        )?;
        let pending = PendingApproval {
            approval: ApprovalId(approval_value),
            operation_hash: request.operation_hash.clone(),
            expires_at,
        };
        self.records.lock().expect("approval lock poisoned").insert(
            approval.0.to_string(),
            Record {
                operation_hash: request.operation_hash,
                expires_at,
                outcome: None,
            },
        );
        Ok(pending)
    }

    /// Decide, at most once. Racing callers get one
    /// [`DecisionOutcome::Decided`] and [`DecisionOutcome::AlreadyDecided`].
    /// A request past its expiry decides deny regardless of the asked
    /// decision.
    ///
    /// The durable audit append happens **before** the record commits:
    /// a refused append leaves the request undecided and answerable —
    /// never silently decided with no audit trail.
    ///
    /// # Errors
    ///
    /// [`ApprovalError::Session`] when the audit append is refused (the
    /// decision is NOT recorded; the request stays answerable).
    ///
    /// # Panics
    ///
    /// Panics if the records lock is poisoned.
    pub fn decide(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        decision: Decision,
        now: Timestamp,
    ) -> Result<DecisionOutcome, ApprovalError> {
        let mut records = self.records.lock().expect("approval lock poisoned");
        let Some(record) = records.get_mut(&approval.0.to_string()) else {
            return Ok(DecisionOutcome::AlreadyDecided {
                outcome: ApprovalOutcome::Unavailable,
            });
        };
        if let Some(outcome) = record.outcome {
            return Ok(DecisionOutcome::AlreadyDecided { outcome });
        }
        let expired = now.0 > record.expires_at.0;
        let outcome = if expired {
            // Expiry is deny — even an allow arrives too late.
            ApprovalOutcome::Unavailable
        } else {
            match decision {
                Decision::AllowOnce => ApprovalOutcome::AllowedOnce,
                // Reject and any future kind deny — deny-by-default is
                // the service's whole posture.
                _ => ApprovalOutcome::Rejected,
            }
        };
        // Audit first, commit second — one lock scope, so racing deciders
        // can neither double-append nor observe a half-decided record.
        self.sessions.open(session)?.append(
            vec![SessionEventData::Approval(ApprovalEvent::Decided {
                approval: ApprovalId(approval.0),
                outcome,
            })],
            now,
        )?;
        record.outcome = Some(outcome);
        Ok(DecisionOutcome::Decided { outcome })
    }

    /// Recheck right before dispatch: the approval must be terminal-allow
    /// for *this exact* payload and unexpired.
    ///
    /// # Panics
    ///
    /// Panics if the records lock is poisoned.
    #[must_use]
    pub fn recheck(&self, approval: &ApprovalId, operation_hash: &str, now: Timestamp) -> Recheck {
        let records = self.records.lock().expect("approval lock poisoned");
        let Some(record) = records.get(&approval.0.to_string()) else {
            return Recheck::Unknown;
        };
        if record.operation_hash != operation_hash {
            return Recheck::HashMismatch;
        }
        if now.0 > record.expires_at.0 {
            return Recheck::Deny;
        }
        match record.outcome {
            Some(ApprovalOutcome::AllowedOnce) => Recheck::Allow,
            Some(_) => Recheck::Deny,
            None => Recheck::Pending,
        }
    }
}

/// A safe message for UI display of a pending request.
#[must_use]
pub fn pending_summary(request: &ApprovalRequest) -> SafeString {
    SafeString(format!(
        "approval needed: {} (submitted by {})",
        request.summary, request.principal.0
    ))
}
