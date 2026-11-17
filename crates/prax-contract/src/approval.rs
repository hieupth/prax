//! The approval-bridge seam: the `ask` verdict contract shared by the
//! tool that asks (bash) and whoever can answer (a gateway, a test, an
//! operator preset). Contract-owned so neither side depends on the
//! other (audit V-06).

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

use std::sync::Arc;

use crate::session::SessionId;
use uuid::Uuid;

/// What a human (or an authorized client acting for one) may decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Permit this exact operation once.
    AllowOnce,
    /// Reject it.
    Reject,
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
}

/// How an `ask` verdict gets answered. Tests decide instantly; a
/// gateway rounds the request to a human.
pub trait ApprovalDecider: Send + Sync {
    /// Decide one pending ask from what the asking tool disclosed.
    fn decide(&self, ask: &ApprovalAsk) -> Decision;
}

/// The publishable wrapper for an [`ApprovalDecider`] under the
/// `prax/approval-decider` slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does). The gateway publishes
/// it after boot; the shell's bash plugin consumes it at its own
/// apply — which runs LATER, so the ordering works without a global.
pub struct ApprovalDeciderService {
    /// The human-routing implementation.
    pub decider: Arc<dyn ApprovalDecider>,
}

impl std::fmt::Debug for ApprovalDeciderService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalDeciderService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for ApprovalDeciderService {
    const NAME: &'static str =
        <crate::service::ApprovalDeciderBridge as cordis_core::Service>::NAME;
}

/// Identity of one policy decision request. Bound to an operation hash,
/// principal, scope, and expiry; decided at most once (contract §6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ApprovalId(
    /// Unique approval identity.
    pub Uuid,
);
