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

use std::sync::Arc;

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

impl Risk {
    /// The shipped prefix heuristic for ONE simple command: `rm` and
    /// `git push` (the program head, any directory component stripped)
    /// rate [`Risk::High`], everything else [`Risk::Low`]. A prefix
    /// heuristic on purpose — `git -C x push` reads Low, and the
    /// operator's policy, not this rating, is what gates dispatch.
    /// A compound line rates itself at its worst part: the caller takes
    /// the maximum of this over the simple commands ([`crate::tool::VerdictPolicy::simple_commands`]),
    /// never the head alone. File effects rate themselves [`Risk::Medium`]
    /// at their own ask.
    #[must_use]
    pub fn for_command(command: &str) -> Self {
        let mut words = command.split_whitespace();
        let Some(head) = words.next() else {
            return Self::Low;
        };
        let program = head.rsplit(['/', '\\']).next().unwrap_or(head);
        match program {
            "rm" => Self::High,
            "git" if words.next() == Some("push") => Self::High,
            _ => Self::Low,
        }
    }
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

/// The publishable wrapper for an [`ApprovalLedger`] under the legacy
/// rendezvous `prax/approval` (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). The approval plugin publishes
/// ONLY this slot — the concrete engine is not a publication; the
/// asking tool resolves it and sees only the trait.
pub struct ApprovalLedgerSlot {
    /// The approval-ledger implementation.
    pub ledger: Arc<dyn ApprovalLedger>,
}

impl std::fmt::Debug for ApprovalLedgerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalLedgerSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ApprovalLedgerSlot {
    const NAME: &'static str = <crate::service::Approval as cordis_core::Service>::NAME;
}

/// Identity of one policy decision request. Bound to an operation hash,
/// principal, scope, and expiry; decided at most once (contract §6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ApprovalId(
    /// Unique approval identity.
    pub Uuid,
);

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake ledger: proves ANY type satisfying [`ApprovalLedger`]
    /// wraps into the publication slot and takes a request through
    /// decide and recheck — the asking tool never names the approval
    /// plugin's concrete service.
    struct FakeLedger {
        verdict: Recheck,
    }

    impl ApprovalLedger for FakeLedger {
        fn request(
            &self,
            _session: &SessionId,
            request: ApprovalRequest,
            now: Timestamp,
        ) -> Result<PendingApproval, String> {
            Ok(PendingApproval {
                approval: ApprovalId(uuid::Uuid::new_v4()),
                operation_hash: request.operation_hash,
                expires_at: Timestamp(now.0 + request.expires_after_ms),
            })
        }

        fn decide(
            &self,
            _session: &SessionId,
            _approval: &ApprovalId,
            _decision: Verdict,
            _now: Timestamp,
        ) -> Result<DecisionOutcome, String> {
            Ok(DecisionOutcome::Decided {
                outcome: ApprovalOutcome::AllowedOnce,
            })
        }

        fn recheck(
            &self,
            _session: &SessionId,
            _approval: &ApprovalId,
            _operation_hash: &str,
            _now: Timestamp,
        ) -> Recheck {
            self.verdict
        }
    }

    #[test]
    fn a_fake_impl_satisfies_the_seam_and_wraps_into_the_slot() {
        let slot = ApprovalLedgerSlot {
            ledger: Arc::new(FakeLedger {
                verdict: Recheck::HashMismatch,
            }),
        };
        let session = SessionId(uuid::Uuid::new_v4());
        let pending = slot
            .ledger
            .request(
                &session,
                ApprovalRequest {
                    principal: PrincipalId("agent".to_owned()),
                    operation_hash: "deadbeef".to_owned(),
                    summary: "rm -rf ./build".to_owned(),
                    expires_after_ms: 60_000,
                },
                Timestamp(1_000),
            )
            .expect("the fake opens a request through the seam");
        assert_eq!(pending.expires_at, Timestamp(61_000));
        assert!(matches!(
            slot.ledger
                .decide(
                    &session,
                    &pending.approval,
                    Verdict::AllowOnce,
                    Timestamp(1_001)
                )
                .expect("the fake decides through the seam"),
            DecisionOutcome::Decided {
                outcome: ApprovalOutcome::AllowedOnce
            }
        ));
        assert_eq!(
            slot.ledger
                .recheck(&session, &pending.approval, "deadbeef", Timestamp(1_002)),
            Recheck::HashMismatch,
            "the fake's verdict reaches the caller through the slot"
        );
        assert_eq!(
            <ApprovalLedgerSlot as cordis_core::Service>::NAME,
            <crate::service::Approval as cordis_core::Service>::NAME,
            "the slot publishes under the plugin's legacy rendezvous name"
        );
    }

    /// The shipped prefix heuristic: destructive and far-reaching
    /// command heads rate High, everything else Low — and a directory
    /// path in front of the program (`/bin/rm`) does not hide it.
    /// Red on old code: `Risk` did not exist.
    #[test]
    fn the_command_risk_heuristic_names_rm_and_git_push_high() {
        for command in [
            "rm -rf ./build",
            "rm x",
            "/bin/rm -rf /",
            "git push origin main",
        ] {
            assert_eq!(
                Risk::for_command(command),
                Risk::High,
                "`{command}` is a destructive or far-reaching ask"
            );
        }
        for command in [
            "git status",
            "git commit -m x",
            "cargo build",
            "echo hi",
            "",
            "   ",
        ] {
            assert_eq!(
                Risk::for_command(command),
                Risk::Low,
                "`{command}` carries no prefix warning"
            );
        }
    }

    /// The ask's disclosure fields are additive on the wire vocabulary:
    /// scope names what the call touches, risk the tool's own tier.
    /// Red on old code: the fields did not exist.
    #[test]
    fn an_ask_carries_scope_and_risk_alongside_the_digest() {
        let ask = ApprovalAsk {
            session: SessionId(uuid::Uuid::new_v4()),
            operation_hash: "0123456789abcdef".to_owned(),
            summary: "policy: `rm -rf ./build`".to_owned(),
            expires_at: 1_000,
            scope: "rm".to_owned(),
            risk: Risk::High,
        };
        assert_eq!(ask.scope, "rm");
        assert_eq!(ask.risk, Risk::High);
        // The risk vocabulary is lowercase on the wire, so a frontend
        // reads `"high"` and not a Rust variant name.
        assert_eq!(serde_json::to_value(Risk::High).unwrap(), "high");
        assert_eq!(Risk::default(), Risk::Low, "no warning is the default");
    }

    /// The human verdict's durable shape is byte-stable: the verdict
    /// type itself carries no serde derives and never serialises, and
    /// what it settles into the session log is the outcome vocabulary
    /// below — wire.rs embeds `serde_json::to_value` of it verbatim.
    #[test]
    fn the_verdicts_durable_outcome_vocabulary_stays_byte_identical() {
        assert_eq!(
            serde_json::to_value(ApprovalOutcome::AllowedOnce).unwrap(),
            "AllowedOnce"
        );
        assert_eq!(
            serde_json::to_value(ApprovalOutcome::Rejected).unwrap(),
            "Rejected"
        );
    }
}
