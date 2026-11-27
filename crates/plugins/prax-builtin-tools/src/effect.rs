//! The checkpoint-ledger effect transaction, ONCE: durable intent →
//! dispatch marker → one terminal settlement, with the
//! Failed-vs-UnknownEffect discipline every effectful built-in tool
//! settles by. `run`, `write`, and `edit` open their transactions here
//! and never talk to the ledger directly, so the three cannot drift.
//!
//! The discipline, in one breath: a refusal BEFORE dispatch — the intent
//! would not open, the marker would not land, the sandbox said no —
//! settles the call as a plain `Failed` saying nothing was executed,
//! never `UnknownEffect`, which would forbid a retry that is actually
//! safe. Only a ledger that refuses even that failure settlement, or the
//! settlement of an effect that already ran, surfaces as the honest
//! unknown.

use std::sync::{Arc, Mutex};

use prax_contract::approval::{
    ApprovalAsk, ApprovalDecider, ApprovalId, ApprovalLedger, ApprovalRequest,
    Decision as ApprovalDecision, Recheck, Risk,
};
use prax_contract::auth::PrincipalId;
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::ledger::{EffectLedger, EffectPermit};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{
    AgentId, FileSnapshot, OperationId, SessionId, Timestamp, now_millis,
};
use prax_contract::tool::{Decision as PolicyDecision, NamespacedName, ToolOutcome, VerdictPolicy};

/// One opened ledger transaction: the intent is durable; the dispatch
/// marker and the one settlement are still owed. `policy` names the
/// tool in the ledger's intent and in the model-facing wording.
///
/// Every fallible step returns the tool's final outcome boxed: an
/// outcome is large, and the step's `Ok` side is all the tool wants on
/// the common path.
pub(crate) struct Transaction<'a> {
    ledger: &'a dyn EffectLedger,
    policy: &'a str,
    permit: EffectPermit,
    /// Every fact of the transaction is stamped with the clock reading
    /// taken when it opened (never one borrowed from the call's start —
    /// an approval may have waited minutes for a human).
    now: Timestamp,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("policy", &self.policy)
            .field("permit", &self.permit)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl<'a> Transaction<'a> {
    /// Open the transaction: record the intent durably. Nothing external
    /// may run before this returns `Ok`. `Err` is the honest
    /// pre-dispatch refusal — a plain `Failed` saying nothing was
    /// executed, never `UnknownEffect`. The intent is attributed to the
    /// REAL caller (`agent`) and the session it settles through — in the
    /// gateway flow the two differ, and the audit trail must say which
    /// agent drove the effect. A file write/edit passes the file's state
    /// BEFORE the mutation in `before`; every other effect passes `None`.
    pub(crate) fn open(
        ledger: &'a dyn EffectLedger,
        session: &SessionId,
        agent: &AgentId,
        input_hash: &str,
        policy: &'a str,
        before: Option<&FileSnapshot>,
        now: Timestamp,
    ) -> Result<Self, Box<ToolOutcome>> {
        let permit = ledger.begin_effect(
            session,
            input_hash,
            PrincipalId("agent".to_owned()),
            PolicyRef(policy.to_owned()),
            (agent.clone(), session.clone()),
            before,
            now,
        );
        match permit {
            Ok(permit) => Ok(Self {
                ledger,
                policy,
                permit,
                now,
            }),
            Err(reason) => {
                let text = format!(
                    "the effect ledger refused to open this {policy} transaction \
                     ({reason}); nothing was executed"
                );
                Err(Box::new(failed(internal(reason), text)))
            }
        }
    }

    /// The permit every provenance of this effect traces back to.
    pub(crate) fn permit(&self) -> &EffectPermit {
        &self.permit
    }

    /// Record the dispatch marker. The external effect runs strictly
    /// AFTER this returns `Ok(())`. `Err` is the settled failure saying
    /// nothing was executed — or the honest unknown when even that
    /// settlement was refused.
    pub(crate) fn mark_dispatched(&self) -> Result<(), Box<ToolOutcome>> {
        if self.ledger.mark_dispatched(&self.permit, self.now).is_err() {
            let reason = format!("the {} dispatch marker could not be recorded", self.policy);
            return Err(Box::new(self.settle_before_dispatch(
                internal(format!("{reason}; nothing was executed")),
                format!(
                    "{reason}, so nothing was executed; the ledger transaction is \
                     settled failed"
                ),
                "the dispatch-marker failure could not be recorded",
            )));
        }
        Ok(())
    }

    /// Settle a refusal that happened BEFORE dispatch: nothing external
    /// ran, so the honest settlement is `Failed(error)` and the call
    /// reads `text`. Only a ledger that refuses even this settlement
    /// surfaces as the unknown — with `unknown_reason` as its diagnostic.
    pub(crate) fn settle_before_dispatch(
        &self,
        error: Error,
        text: String,
        unknown_reason: &str,
    ) -> ToolOutcome {
        if self
            .ledger
            .settle(
                &self.permit,
                EffectStatus::Failed {
                    error: error.clone(),
                },
                self.now,
            )
            .is_err()
        {
            return unknown(&self.permit, unknown_reason);
        }
        failed(error, text)
    }

    /// Settle the effect that RAN with its observed status. `Err` is the
    /// honest `UnknownEffect`: the ledger could not record the receipt,
    /// so the call must not read as a known outcome.
    pub(crate) fn settle(&self, status: EffectStatus) -> Result<(), Box<ToolOutcome>> {
        if self.ledger.settle(&self.permit, status, self.now).is_err() {
            return Err(Box::new(unknown(
                &self.permit,
                "the settlement could not be recorded",
            )));
        }
        Ok(())
    }
}

fn failed(error: Error, text: String) -> ToolOutcome {
    ToolOutcome::Failed {
        error,
        content: vec![ContentBlock::Text { text }],
    }
}

fn internal(reason: String) -> Error {
    Error::Internal {
        cause: Arc::new(std::io::Error::other(reason)),
    }
}

/// The honest unknown: dispatch may have happened and no receipt exists,
/// so automatic retry is forbidden. The reason rides as the diagnostic
/// receipt an operator reads.
pub(crate) fn unknown(permit: &EffectPermit, reason: &str) -> ToolOutcome {
    ToolOutcome::UnknownEffect {
        operation: OperationId(permit.operation.0),
        last_observed: Some(Receipt {
            kind: "diagnostic".to_owned(),
            evidence: serde_json::Value::String(reason.to_owned()),
        }),
    }
}

/// Digest of the exact payload an intent (and an approval) binds to,
/// hex-encoded. FNV-1a (64-bit, a fixed published algorithm): the digest
/// is persisted in the durable ledger and approval events, and std's
/// `DefaultHasher` explicitly does NOT stabilize its algorithm across
/// releases or runs — which would make cross-run audit correlation
/// meaningless.
///
/// Collision properties, stated honestly: FNV-1a-64 is NOT
/// collision-resistant. Accidental collisions sit at the birthday bound
/// (~2^32 distinct payloads), and an adversary choosing payloads can
/// craft a colliding pair cheaply. The digest is an audit-CORRELATION
/// anchor — it binds durable records to each other and to a payload for
/// humans and tests — never cryptographic proof that two payloads are
/// identical; a threat model that includes a payload-crafting adversary
/// needs a versioned, stronger digest migrated across the ledger and
/// approval records (serde-additive for the recorded ones).
pub(crate) fn arguments_hash(payload: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in payload.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// How long an approval request stays answerable (shared by the
/// self-gated tools; `run` carries a test-shortened override, write and
/// edit use this directly).
pub(crate) const APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;

/// What a self-gated call discloses when it asks for approval: the
/// exact payload it binds to (digest and human-readable summary), the
/// FE-A5 ask disclosure (`scope`, `risk`), and the request's TTL. The
/// summary is named by the caller; the chain prefixes the policy's ask
/// reason only when it actually asks, so the ledger and the deciding
/// human see the identical final text.
pub(crate) struct AskSpec {
    /// Exact payload digest the ask — and the approval it opens —
    /// binds to.
    pub(crate) operation_hash: String,
    /// One-line summary of the payload, named by the caller.
    pub(crate) payload_summary: String,
    /// FE-A5 disclosure: what the call touches. Presentation for the
    /// deciding human, never authorization.
    pub(crate) scope: String,
    /// FE-A5 disclosure: the tool's own risk tier.
    pub(crate) risk: Risk,
    /// How long the opened approval request stays answerable.
    pub(crate) ttl_ms: u64,
}

/// The `ask` guard chain, ONCE for every self-gated built-in tool:
/// open the approval request in the ledger, round it to the attached
/// decider, and record the decision. `Some` is the ledgered approval id
/// every dispatch rechecks right before the effect begins; `None` means
/// the approver rejected (or could not be asked — no decider is
/// deny-by-default, the safe direction).
///
/// The summary is built ONCE here — the policy's `reason` prefixed onto
/// [`AskSpec::payload_summary`] — and the SAME string is recorded in
/// the ledger and handed to the decider, so a human approves exactly
/// what the durable record proves was asked. Each ledger fact is
/// stamped with the clock reading taken when it is written, never one
/// borrowed from the call's start: the gateway's decider blocks until a
/// human answers, so an allow that arrives after the request's expiry
/// is decided — and refused — against the time it arrived. `AllowOnce`
/// is the only permit an approval can grant; everything else collapses
/// to Reject.
pub(crate) fn round_ask_to_decider(
    decider: Option<Arc<dyn ApprovalDecider>>,
    approval: &dyn ApprovalLedger,
    session: &SessionId,
    reason: &str,
    ask: AskSpec,
) -> Option<ApprovalId> {
    let decider = decider?;
    let summary = format!("{reason}: {}", ask.payload_summary);
    let request = ApprovalRequest {
        principal: PrincipalId("agent".to_owned()),
        operation_hash: ask.operation_hash,
        summary: summary.clone(),
        expires_after_ms: ask.ttl_ms,
    };
    let pending = approval.request(session, request, now_millis()).ok()?;
    // The decider sees what the ledger recorded — session, exact
    // operation digest, summary, expiry — never more, never less. The
    // FE-A5 disclosure fields (scope, risk) ride along as presentation
    // for the deciding human; the digest stays the binding.
    let asked = decider.decide(&ApprovalAsk {
        session: SessionId(session.0),
        operation_hash: pending.operation_hash.clone(),
        summary,
        expires_at: pending.expires_at.0,
        scope: ask.scope,
        risk: ask.risk,
    });
    let decision = match asked {
        ApprovalDecision::AllowOnce => ApprovalDecision::AllowOnce,
        _ => ApprovalDecision::Reject,
    };
    let recorded = approval.decide(session, &pending.approval, decision, now_millis());
    if recorded.is_err() || decision != ApprovalDecision::AllowOnce {
        return None;
    }
    Some(pending.approval)
}

/// The guard chain every self-gated built-in tool carries — the same
/// trio: the verdict policy decides the door, the approval ledger
/// records the ask, the decider answers it. ONE copy here, so `run`,
/// `write`, and `edit` cannot drift apart on who may act.
pub(crate) struct GuardChain {
    policy: Arc<dyn VerdictPolicy>,
    approval: Arc<dyn ApprovalLedger>,
    /// Who answers `ask` verdicts; until one is attached, an `ask`
    /// refuses (deny-by-default, the safe direction — no human-routing
    /// bridge in the stack).
    decider: Mutex<Option<Arc<dyn ApprovalDecider>>>,
}

impl GuardChain {
    pub(crate) fn new(policy: Arc<dyn VerdictPolicy>, approval: Arc<dyn ApprovalLedger>) -> Self {
        Self {
            policy,
            approval,
            decider: Mutex::new(None),
        }
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    pub(crate) fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.decider
            .lock()
            .expect("guard-chain decider lock poisoned")
            .replace(decider);
    }

    fn decider(&self) -> Option<Arc<dyn ApprovalDecider>> {
        self.decider
            .lock()
            .expect("guard-chain decider lock poisoned")
            .clone()
    }

    /// The approval ledger behind the chain, for a caller's own
    /// dispatch-time recheck wording (`run` names the command; the
    /// file tools share [`GuardChain::recheck`]).
    pub(crate) fn approval(&self) -> &Arc<dyn ApprovalLedger> {
        &self.approval
    }

    /// The policy's own split of a command line into simple commands
    /// ([`VerdictPolicy::simple_commands`]); empty when the policy does
    /// not implement the split. Presentation input for an ask's risk
    /// tier, never for authorization.
    pub(crate) fn simple_commands(&self, line: &str) -> Vec<String> {
        self.policy.simple_commands(line)
    }

    /// Open the approval request and round it to the attached decider
    /// (the chain in [`round_ask_to_decider`]). `Some` is the ledgered
    /// approval dispatch rechecks; `None` means the approver rejected
    /// (or could not be asked).
    fn ask(&self, session: &SessionId, reason: &str, ask: AskSpec) -> Option<ApprovalId> {
        round_ask_to_decider(self.decider(), self.approval.as_ref(), session, reason, ask)
    }

    /// The dispatch-time approval recheck: `Ok(())` dispatches, `Err`
    /// is the client-safe refusal naming the ledger's verdict.
    pub(crate) fn recheck(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        operation_hash: &str,
        now: Timestamp,
    ) -> Result<(), String> {
        match self
            .approval
            .recheck(session, approval, operation_hash, now)
        {
            Recheck::Allow => Ok(()),
            verdict => Err(format!(
                "the approval no longer permits this mutation at dispatch \
                 ({verdict:?}); request it again"
            )),
        }
    }

    /// The verdict leg of the guard chain, used as-is by `write` and
    /// `edit`: the policy verdict decides the door; an `ask` verdict
    /// yields the ledgered approval dispatch rechecks (nobody to ask is
    /// a refusal); an outright `allow` carries none; and the
    /// dispatch-time policy-swap revalidation must still pass. `Err` is
    /// the settled refusal — the call never reaches the effect. The
    /// ask's binding and disclosure ride in [`AskSpec`]; the chain
    /// prefixes the policy's ask reason onto its payload summary.
    pub(crate) fn authorize(
        &self,
        session: &SessionId,
        tool: &NamespacedName,
        ask: AskSpec,
    ) -> Result<Option<ApprovalId>, Box<ToolOutcome>> {
        let decision = self.policy.decide(tool);
        self.authorize_decided(session, tool, &decision, ask)
    }

    /// The argument-aware leg, used by `run`: the policy decides WITH
    /// the call's command line in hand (a command-prefix allowlist can
    /// allow outright where the tool-level verdict would ask), then the
    /// same ask-and-revalidate chain as [`Self::authorize`].
    pub(crate) fn authorize_call(
        &self,
        session: &SessionId,
        tool: &NamespacedName,
        args_summary: &str,
        ask: AskSpec,
    ) -> Result<Option<ApprovalId>, Box<ToolOutcome>> {
        let decision = self.policy.decide_call(tool, args_summary);
        self.authorize_decided(session, tool, &decision, ask)
    }

    /// The shared tail of both legs: seal the decision, ask or not,
    /// and revalidate the seal against a mid-flight policy swap.
    fn authorize_decided(
        &self,
        session: &SessionId,
        tool: &NamespacedName,
        decision: &PolicyDecision,
        ask: AskSpec,
    ) -> Result<Option<ApprovalId>, Box<ToolOutcome>> {
        let sealed = self.policy.seal(decision.clone());
        let approval = match decision {
            PolicyDecision::Deny { reason } => return Err(Box::new(refused(reason))),
            PolicyDecision::Ask { reason } => match self.ask(session, reason, ask) {
                Some(approval) => Some(approval),
                None => {
                    return Err(Box::new(refused(&format!(
                        "{tool} call was rejected by the approver"
                    ))));
                }
            },
            PolicyDecision::Allow => None,
            _ => return Err(Box::new(refused("policy verdict of an unknown kind"))),
        };
        if !self.policy.still_current(&sealed) {
            return Err(Box::new(refused(
                "the permission policy changed mid-flight; retry the call",
            )));
        }
        Ok(approval)
    }
}

/// The guard-chain refusal: the call never reached the effect, and the
/// reason is the policy's or the approver's own client-safe wording.
pub(crate) fn refused(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::SecurityDenied {
            policy: PolicyRef(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::error::CancelCause;
    use std::sync::Mutex;

    /// Which ledger step the fake refuses.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Refusal {
        /// `begin_effect` refuses: the intent never opens.
        Begin,
        /// `mark_dispatched` refuses: the marker never lands.
        Marker,
        /// Every `settle` refuses.
        Settle,
        /// The marker refuses AND the failure settlement refuses too.
        MarkerAndSettle,
    }

    /// The ledger as the effect module's consumer sees it: a fake that
    /// records every step it was asked (and every status it settled) and
    /// refuses the chosen one, so each discipline path is exercised at
    /// the module seam without a session store or a failing-sink rig.
    #[derive(Debug, Default)]
    struct FakeLedger {
        steps: Mutex<Vec<&'static str>>,
        settled: Mutex<Vec<EffectStatus>>,
        refusals: Mutex<Vec<Refusal>>,
        parents: Mutex<Vec<(AgentId, SessionId)>>,
    }

    impl FakeLedger {
        fn refusing(refusals: &[Refusal]) -> Arc<Self> {
            Arc::new(Self {
                steps: Mutex::new(Vec::new()),
                settled: Mutex::new(Vec::new()),
                refusals: Mutex::new(refusals.to_vec()),
                parents: Mutex::new(Vec::new()),
            })
        }

        /// Record one step; refuse it when the script names any of
        /// `refused_by`.
        fn step(&self, step: &'static str, refused_by: &[Refusal]) -> Result<(), String> {
            self.steps.lock().expect("steps lock").push(step);
            let refusals = self.refusals.lock().expect("refusals lock");
            if refusals.iter().any(|refusal| refused_by.contains(refusal)) {
                return Err(format!("injected refusal at {step}"));
            }
            Ok(())
        }

        fn steps(&self) -> Vec<&'static str> {
            self.steps.lock().expect("steps lock").clone()
        }

        fn settlements(&self) -> Vec<EffectStatus> {
            self.settled.lock().expect("settled lock").clone()
        }
    }

    impl EffectLedger for FakeLedger {
        fn begin_effect(
            &self,
            session: &SessionId,
            _input_hash: &str,
            _actor: PrincipalId,
            _policy: PolicyRef,
            parent: (AgentId, SessionId),
            _before: Option<&FileSnapshot>,
            _now: Timestamp,
        ) -> Result<EffectPermit, String> {
            self.step("begin", &[Refusal::Begin])?;
            self.parents.lock().expect("parents lock").push(parent);
            Ok(EffectPermit {
                operation: OperationId(uuid::Uuid::new_v4()),
                session: session.clone(),
            })
        }

        fn mark_dispatched(&self, _permit: &EffectPermit, _now: Timestamp) -> Result<(), String> {
            self.step("mark", &[Refusal::Marker, Refusal::MarkerAndSettle])
        }

        fn settle(
            &self,
            _permit: &EffectPermit,
            status: EffectStatus,
            _now: Timestamp,
        ) -> Result<(), String> {
            self.step("settle", &[Refusal::Settle, Refusal::MarkerAndSettle])?;
            self.settled.lock().expect("settled lock").push(status);
            Ok(())
        }
    }

    fn session() -> SessionId {
        SessionId(uuid::Uuid::new_v4())
    }

    /// The text block of a failed/unknown outcome, for the assertions.
    fn text_of(outcome: &ToolOutcome) -> &str {
        match outcome {
            ToolOutcome::Failed { content, .. } | ToolOutcome::Succeeded { content, .. } => {
                match content.first() {
                    Some(ContentBlock::Text { text }) => text,
                    other => panic!("no text block, got {other:?}"),
                }
            }
            other => panic!("expected a settled content outcome, got {other:?}"),
        }
    }

    /// RED-TEAM: the intent attributed every effect to
    /// `(AgentId(session.0), session)` — a fabricated agent equal to the
    /// session, wrong the moment the caller's agent id differs from it
    /// (the gateway flow). Each transaction must attribute its intent to
    /// the real caller and the session the effect settles through.
    #[test]
    fn an_intent_attributes_the_effect_to_its_own_agent_and_session() {
        let ledger = FakeLedger::refusing(&[]);
        let session_a = session();
        let session_b = session();
        let agent_a = AgentId(uuid::Uuid::new_v4());
        let agent_b = AgentId(uuid::Uuid::new_v4());
        Transaction::open(
            ledger.as_ref(),
            &session_a,
            &agent_a,
            "hash",
            "builtin/run",
            None,
            Timestamp(1),
        )
        .expect("the first transaction opens");
        Transaction::open(
            ledger.as_ref(),
            &session_b,
            &agent_b,
            "hash",
            "builtin/run",
            None,
            Timestamp(2),
        )
        .expect("the second transaction opens");
        assert_eq!(
            *ledger.parents.lock().expect("parents lock"),
            vec![(agent_a, session_a), (agent_b, session_b)],
            "each intent is attributed to its own (agent, session) pair"
        );
    }

    #[test]
    fn an_opened_transaction_runs_intent_marker_settlement_in_order() {
        let ledger = FakeLedger::refusing(&[]);
        let session = session();
        let transaction = Transaction::open(
            ledger.as_ref(),
            &session,
            &AgentId(session.0),
            "hash",
            "builtin/run",
            None,
            Timestamp(1),
        )
        .expect("nothing refuses: the transaction opens");
        transaction.mark_dispatched().expect("the marker lands");
        let status = EffectStatus::Succeeded {
            receipt: Receipt {
                kind: "exit".to_owned(),
                evidence: serde_json::json!({ "code": 0 }),
            },
        };
        transaction
            .settle(status.clone())
            .expect("the settlement lands");
        assert_eq!(
            ledger.steps(),
            vec!["begin", "mark", "settle"],
            "intent, dispatch marker, one settlement — in that order"
        );
        assert_eq!(
            ledger.settlements(),
            vec![status],
            "the caller's status is what the ledger settled"
        );
    }

    /// A refused open happens BEFORE anything dispatched, yet must settle
    /// as a plain failure — `UnknownEffect` ("dispatch may have happened,
    /// never retry") would forbid a retry that is actually safe.
    #[test]
    fn a_refused_open_is_a_failed_call_where_nothing_executed() {
        let ledger = FakeLedger::refusing(&[Refusal::Begin]);
        let session = session();
        let outcome = *Transaction::open(
            ledger.as_ref(),
            &session,
            &AgentId(session.0),
            "hash",
            "builtin/write",
            None,
            Timestamp(1),
        )
        .expect_err("the open refuses");
        match &outcome {
            ToolOutcome::Failed {
                error: Error::Internal { .. },
                ..
            } => {}
            other => panic!("a pre-dispatch refusal is a Failed, got {other:?}"),
        }
        let text = text_of(&outcome);
        assert!(text.contains("ledger"), "names the refusing ledger: {text}");
        assert!(text.contains("builtin/write"), "names the effect: {text}");
        assert!(
            text.contains("nothing was executed"),
            "states that nothing ran: {text}"
        );
        assert!(
            text.contains("injected refusal at begin"),
            "carries the ledger's own words: {text}"
        );
        assert_eq!(
            ledger.steps(),
            vec!["begin"],
            "nothing was marked or settled for a refused open"
        );
    }

    /// A refused dispatch marker: the effect dispatches strictly AFTER
    /// the marker, so nothing ran. The ledger records a failed
    /// settlement that says so, and the call settles Failed — the
    /// original red-team bug settled this as `UnknownEffect`.
    #[test]
    fn a_refused_marker_settles_failed_and_nothing_executed() {
        let ledger = FakeLedger::refusing(&[Refusal::Marker]);
        let session = session();
        let transaction = Transaction::open(
            ledger.as_ref(),
            &session,
            &AgentId(session.0),
            "hash",
            "builtin/edit",
            None,
            Timestamp(1),
        )
        .expect("the intent opens");
        let outcome = *transaction
            .mark_dispatched()
            .expect_err("the marker refuses");
        assert!(
            matches!(
                &outcome,
                ToolOutcome::Failed {
                    error: Error::Internal { .. },
                    ..
                }
            ),
            "a refused marker is a Failed, never UnknownEffect: {outcome:?}"
        );
        let text = text_of(&outcome);
        assert!(
            text.contains("the builtin/edit dispatch marker could not be recorded"),
            "names the refused step and the effect: {text}"
        );
        assert!(
            text.contains("nothing was executed"),
            "states that nothing ran: {text}"
        );
        assert_eq!(
            ledger.steps(),
            vec!["begin", "mark", "settle"],
            "the refused marker is settled failed exactly once"
        );
        let settled = ledger.settlements();
        assert_eq!(settled.len(), 1, "one settlement, got {settled:?}");
        assert!(
            matches!(
                &settled[0],
                EffectStatus::Failed {
                    error: Error::Internal { .. },
                    ..
                }
            ),
            "the ledger holds the Failed(Internal) settlement: {:?}",
            settled[0]
        );
    }

    /// The marker refused AND the ledger refused even the failure
    /// settlement: the transaction is left open, so the honest outcome
    /// is the unknown — carrying the permit's operation.
    #[test]
    fn a_refused_marker_whose_failure_settlement_is_refused_is_the_unknown() {
        let ledger = FakeLedger::refusing(&[Refusal::MarkerAndSettle]);
        let session = session();
        let transaction = Transaction::open(
            ledger.as_ref(),
            &session,
            &AgentId(session.0),
            "hash",
            "builtin/run",
            None,
            Timestamp(1),
        )
        .expect("the intent opens");
        let operation = transaction.permit().operation.clone();
        let outcome = *transaction
            .mark_dispatched()
            .expect_err("the marker refuses");
        match &outcome {
            ToolOutcome::UnknownEffect {
                operation: settled,
                last_observed: Some(receipt),
            } => {
                assert_eq!(settled, &operation, "the unknown names the operation");
                assert_eq!(receipt.kind, "diagnostic");
                assert_eq!(
                    receipt.evidence,
                    serde_json::Value::String(
                        "the dispatch-marker failure could not be recorded".to_owned()
                    ),
                    "the diagnostic says which settlement was refused"
                );
            }
            other => panic!("expected the honest unknown, got {other:?}"),
        }
        assert_eq!(
            ledger.steps(),
            vec!["begin", "mark", "settle"],
            "the failure settlement was attempted exactly once"
        );
        assert!(
            ledger.settlements().is_empty(),
            "nothing landed: the ledger holds the intent and no settlement"
        );
    }

    /// The effect RAN and the ledger refused the settlement: the
    /// operation is dispatched-forever in the ledger, so the call must
    /// read as the unknown — a dropped `let _ =` here once reported a
    /// success the durable log could not prove.
    #[test]
    fn a_refused_settlement_after_the_effect_ran_is_the_unknown() {
        let ledger = FakeLedger::refusing(&[Refusal::Settle]);
        let session = session();
        let transaction = Transaction::open(
            ledger.as_ref(),
            &session,
            &AgentId(session.0),
            "hash",
            "builtin/run",
            None,
            Timestamp(1),
        )
        .expect("the intent opens");
        transaction
            .mark_dispatched()
            .expect("the marker lands: the effect dispatches");
        let operation = transaction.permit().operation.clone();
        let outcome = *transaction
            .settle(EffectStatus::Failed {
                error: Error::Cancelled {
                    cause: CancelCause::Requested,
                },
            })
            .expect_err("the settlement refuses");
        match &outcome {
            ToolOutcome::UnknownEffect {
                operation: settled,
                last_observed: Some(receipt),
            } => {
                assert_eq!(settled, &operation, "the unknown names the operation");
                assert_eq!(
                    receipt.evidence,
                    serde_json::Value::String("the settlement could not be recorded".to_owned()),
                    "the diagnostic says what could not be recorded"
                );
            }
            other => panic!("expected the honest unknown, got {other:?}"),
        }
        assert_eq!(
            ledger.steps(),
            vec!["begin", "mark", "settle"],
            "the settlement was attempted exactly once and never landed"
        );
        assert!(
            ledger.settlements().is_empty(),
            "the ledger is left dispatched-forever — which is exactly why the call is unknown"
        );
    }

    #[test]
    fn arguments_hash_is_the_published_fnv1a_digest() {
        assert_eq!(arguments_hash("cargo build"), fnv1a64_hex("cargo build"));
        assert_eq!(arguments_hash(""), "cbf29ce484222325");
    }

    /// FNV-1a (64-bit), computed independently of the implementation.
    fn fnv1a64_hex(text: &str) -> String {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{hash:016x}")
    }
}
