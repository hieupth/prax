//! The approval-bridge seam: the `ask` verdict contract shared by the
//! tool that asks (bash) and whoever can answer (a gateway, a test, an
//! operator preset). Contract-owned so neither side depends on the
//! other.
//!
//! The same discipline carries the ledger behind an ask: the asking
//! tool opens, decides, and rechecks approval records through
//! [`ApprovalLedger`] here, never through the approval plugin's concrete
//! service, so a second ledger drops in without touching the tool.

// ---------------------------------------------------------------------------
// GROUP — APPROVAL: the human-decision seam
//
// Function: the `ask` verdict contract shared by the tool that asks and
// whoever can answer, plus the `ApprovalId` that binds one decision
// request to the exact operation it concerns.
//
// Situation: the agent decides to run a shell command — an effect on the
// world outside the process — and the permission policy answers "Ask".
// Someone must decide, at most once, before the command may run.
//
// Mechanism:
// 1. The asking tool opens a request; `ApprovalId` binds the exact
//    decision — operation hash + principal + scope + expiry — and is
//    decided at most once; the expiry in the binding is what lets a
//    stale pending decision settle instead of hanging forever.
// 2. The decider sees what the ledger recorded — session, exact digest,
//    summary, expiry — never more, never less; `AllowOnce` is the only
//    permit an approval can grant, everything else collapses to Reject.
// 3. No decider attached (no gateway, a test, an operator preset)?
//    Deny-by-default — the safe direction.
// ---------------------------------------------------------------------------

use crate::auth::PrincipalId;
use crate::session::{ApprovalOutcome, SessionId, Timestamp};
use uuid::Uuid;

/// What a human (or an authorized client acting for one) may decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// Permit this exact operation once.
    AllowOnce,
    /// Reject it.
    Reject,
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

/// The approval-ledger seam: the durable records behind an `ask`
/// verdict — open a request, decide it at most once, and recheck that
/// decision against the exact payload right before dispatch. The
/// decision that authorizes a command is the one in the ledger, never
/// a decider's in-memory answer.
pub trait ApprovalLedger: Send + Sync {
    /// Record a request durably and return its pending handle. The
    /// audit append happens before the record becomes visible to
    /// deciders.
    ///
    /// # Errors
    ///
    /// The ledger's refusal, in its own words; no request exists, so
    /// nobody can be asked and the effect is refused.
    fn request(
        &self,
        session: &SessionId,
        request: ApprovalRequest,
        now: Timestamp,
    ) -> Result<PendingApproval, String>;

    /// Decide, at most once: racing callers get one
    /// [`DecisionOutcome::Decided`] and one
    /// [`DecisionOutcome::AlreadyDecided`]. A request past its expiry
    /// decides deny regardless of the asked decision.
    ///
    /// # Errors
    ///
    /// The ledger's refusal, in its own words; the decision is NOT
    /// recorded and the request stays answerable — so nothing the
    /// decider said authorizes a dispatch yet.
    fn decide(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        decision: Verdict,
        now: Timestamp,
    ) -> Result<DecisionOutcome, String>;

    /// Recheck right before dispatch: the approval must be terminal-allow
    /// for the payload being dispatched and unexpired. `operation_hash`
    /// is the digest of THAT payload, recomputed by the caller at
    /// dispatch time — never the pending handle's echoed copy — and the
    /// implementation compares it against the hash recorded with the
    /// durable request, answering [`Recheck::HashMismatch`] on any
    /// mismatch. (The digest's collision properties are the publishing
    /// hash function's own — FNV-1a-64 in the built-in tools is an
    /// audit-correlation anchor, not a collision-resistant binding.)
    /// Any verdict other than [`Recheck::Allow`] refuses the dispatch.
    fn recheck(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        operation_hash: &str,
        now: Timestamp,
    ) -> Recheck;
}

/// How risky the asked operation is, as the asking tool honestly rates
/// it for the human who decides. Presentation, never authorization: the
/// decision still binds to the operation digest, and `Low` says nothing
/// more than "the tool found no reason to warn". The order is severity
/// (`Low` < `Medium` < `High`), so a compound command line can rate
/// itself at its worst simple command.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Risk {
    /// No reason to warn: reads, builds, lookups.
    #[default]
    Low,
    /// A persistent mutation — a file write or edit.
    Medium,
    /// A destructive or far-reaching effect (`rm`, `git push`).
    High,
}

/// One pending ask, carrying what the asking tool honestly knows: where
/// the approval ledger lives, which exact operation wants authority,
/// what it does, and until when a human may answer. The digest is what
/// makes a decision replayable — a frontend approves a HASH, not a
/// string it was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAsk {
    /// Session the asking tool's approval ledger writes through; also
    /// how a cancel finds the asks still waiting for THIS turn.
    pub session: SessionId,
    /// Hash of the exact operation being approved.
    pub operation_hash: String,
    /// Human-readable summary of what will happen.
    pub summary: String,
    /// Epoch millis when the ask stops being answerable; expiry is deny.
    pub expires_at: u64,
    /// What the call touches, in one string: the command head for
    /// `run`, the path for write/edit. Presentation for the deciding
    /// human — the digest stays the binding.
    pub scope: String,
    /// The asking tool's own risk tier for this operation.
    pub risk: Risk,
}

/// How an `ask` verdict gets answered. Tests decide instantly; a
/// gateway rounds the request to a human.
pub trait ApprovalDecider: Send + Sync {
    /// Decide one pending ask from what the asking tool disclosed.
    fn decide(&self, ask: &ApprovalAsk) -> Verdict;
}

/// Identity of one policy decision request. Bound to an operation hash,
/// principal, scope, and expiry; decided at most once (contract §6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ApprovalId(
    /// Unique approval identity.
    pub Uuid,
);
