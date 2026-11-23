//! The approval engine: durable requests, exactly-once decisions,
//! dispatch-time rechecks. Recorded facts are replayed from the session
//! ledger on first access per session, so decisions survive a restart.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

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
    /// The payload this approval is bound to. `None` for a decision
    /// replayed without its request: it matches no payload, so it
    /// authorizes none.
    operation_hash: Option<String>,
    expires_at: Timestamp,
    outcome: Option<ApprovalOutcome>,
}

/// The in-memory decision state, rebuilt from the durable ledger on
/// first access per session: a service constructed over an existing
/// store inherits the requests and decisions the ledger already holds,
/// so a restart forgets nothing.
#[derive(Default)]
struct Records {
    by_approval: BTreeMap<String, Record>,
    /// Sessions whose approval facts have been replayed into
    /// `by_approval` in this process.
    loaded: HashSet<SessionId>,
}

/// The approval service (`prax/approval`).
pub struct ApprovalService {
    sessions: Arc<SessionCore>,
    records: Mutex<Records>,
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
    /// Build over the session core (audit trail). Recorded approval
    /// facts are replayed from the ledger on first access per session,
    /// so a service over an existing store starts where the last one
    /// stopped.
    #[must_use]
    pub fn new(sessions: Arc<SessionCore>) -> Self {
        Self {
            sessions,
            records: Mutex::new(Records::default()),
        }
    }

    /// The record map, with this session's approval facts replayed from
    /// the durable ledger on first access (once per session, under the
    /// lock, so racing callers replay exactly once). A session that
    /// cannot be opened stays unloaded — the next access retries, and
    /// callers fail on their own `open` either way.
    ///
    /// # Panics
    ///
    /// Panics if the records lock is poisoned.
    fn records_for(&self, session: &SessionId) -> MutexGuard<'_, Records> {
        let mut records = self.records.lock().expect("approval lock poisoned");
        if !records.loaded.contains(session)
            && let Ok(handle) = self.sessions.open(session)
        {
            for event in handle.events(None) {
                let SessionEventData::Approval(fact) = event.data else {
                    continue;
                };
                match fact {
                    ApprovalEvent::Requested {
                        approval,
                        operation_hash,
                        expires_at,
                        ..
                    } => {
                        records
                            .by_approval
                            .entry(approval.0.to_string())
                            .or_insert_with(|| Record {
                                operation_hash: Some(operation_hash),
                                expires_at,
                                outcome: None,
                            });
                    }
                    ApprovalEvent::Decided { approval, outcome } => {
                        // A decision whose request the log does not hold
                        // (another route wrote it) is still terminal: it
                        // cannot be re-decided, and binding no hash it
                        // can authorize nothing.
                        records
                            .by_approval
                            .entry(approval.0.to_string())
                            .and_modify(|record| record.outcome = Some(outcome))
                            .or_insert_with(|| Record {
                                operation_hash: None,
                                expires_at: Timestamp(0),
                                outcome: Some(outcome),
                            });
                    }
                    // A future approval fact adds nothing the ledger's
                    // request/decision pair does not already answer.
                    _ => {}
                }
            }
            records.loaded.insert(session.clone());
        }
        records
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
        // The audit append above committed first; only now does the
        // record become visible to deciders (replaying this session's
        // earlier facts first, on the session's first access here).
        self.records_for(session).by_approval.insert(
            approval.0.to_string(),
            Record {
                operation_hash: Some(request.operation_hash),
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
        let mut records = self.records_for(session);
        let Some(record) = records.by_approval.get_mut(&approval.0.to_string()) else {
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
    /// for *this exact* payload and unexpired. This is the seam the
    /// dispatch guard calls after a decider allows and before the effect
    /// begins — any verdict other than [`Recheck::Allow`] refuses the
    /// dispatch. The session's ledger is replayed on first access, so
    /// the verdict reflects decisions recorded before this service was
    /// constructed.
    ///
    /// # Panics
    ///
    /// Panics if the records lock is poisoned.
    #[must_use]
    pub fn recheck(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        operation_hash: &str,
        now: Timestamp,
    ) -> Recheck {
        let records = self.records_for(session);
        let Some(record) = records.by_approval.get(&approval.0.to_string()) else {
            return Recheck::Unknown;
        };
        if record.operation_hash.as_deref() != Some(operation_hash) {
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
