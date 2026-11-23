//! `builtin/run` — the ONE gated command executor.
//!
//! Everything the old `tool-shell/bash` and `aci/run` pair did, merged:
//! bash's guard chain (policy → `ask` ⇒ approval → revalidation) and
//! checkpoint ledger, aci/run's agent-shaped presentation (exit code
//! first, bounded tail, honest timeout), and a shell context keyed by
//! SESSION so `cd`/`export` persist across the calls of one
//! conversation — through the contract seam, never naming the engine.
//! When a sandbox is mounted, every command also answers the sandbox
//! preflight before dispatch; when none is, the output says so.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_contract::approval::{
    ApprovalAsk, ApprovalDecider, ApprovalId, ApprovalLedger, ApprovalRequest,
    Decision as ApprovalDecision, Recheck,
};
use prax_contract::auth::PrincipalId;
use prax_contract::error::{CancelCause, EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::ledger::{EffectLedger, EffectPermit};
use prax_contract::llm::ContentBlock;
use prax_contract::sandbox::{EnforcementReport, SandboxPreflight};
use prax_contract::session::{AgentId, SessionId, now_millis};
use prax_contract::terminal::{TerminalExecutor, TerminalFailure, TerminalOutput};
use prax_contract::tool::{
    Decision as PolicyDecision, NamespacedName, Provenance, Scheduling, ToolContext,
    ToolDefinition, ToolImpl, ToolOutcome, VerdictPolicy,
};

use crate::effect::{Transaction, arguments_hash, unknown};
use crate::invalid;

/// How long an approval request stays answerable.
const APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;

/// Default per-command budget.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Hard ceiling for a model-supplied timeout (10 minutes).
const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// Maximum characters of output returned.
pub(crate) const RUN_MAX_CHARS: usize = 4000;

/// A decider that always answers one way (tests, operator presets).
pub struct Always(pub ApprovalDecision);

impl std::fmt::Debug for Always {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Always").finish_non_exhaustive()
    }
}

impl ApprovalDecider for Always {
    fn decide(&self, _ask: &ApprovalAsk) -> ApprovalDecision {
        self.0
    }
}

/// The ledgered approval an `ask` verdict produced. Dispatch rechecks
/// it right before the effect begins: the decision that authorizes a
/// command is the one in the ledger, never the decider's in-memory
/// answer — and the payload binding is established at dispatch by
/// presenting the RECOMPUTED digest of the command being dispatched
/// against the hash the ledger recorded, never by echoing this
/// permit's in-memory copy back to it.
struct ApprovalPermit {
    approval: ApprovalId,
}

/// The `builtin/run` tool.
pub struct RunTool {
    executor: Arc<dyn TerminalExecutor>,
    policy: Arc<dyn VerdictPolicy>,
    approval: Arc<dyn ApprovalLedger>,
    ledger: Arc<dyn EffectLedger>,
    decider: Mutex<Option<Arc<dyn ApprovalDecider>>>,
    sandbox: Mutex<Option<Arc<dyn SandboxPreflight>>>,
    /// How long one approval request stays answerable. Production uses
    /// [`APPROVAL_TTL_MS`]; this crate's own tests shorten it to prove
    /// that an allow granted after the expiry never dispatches.
    approval_ttl_ms: u64,
}

impl std::fmt::Debug for RunTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunTool").finish_non_exhaustive()
    }
}

impl RunTool {
    /// Assemble from the contract seams: the executor plus any
    /// implementation of the verdict policy, the approval ledger, and
    /// the effect ledger (the tool stores each as its trait object).
    /// `decider` answers `ask` verdicts; attach one with
    /// [`attach_decider`](Self::attach_decider) — until then, `ask`
    /// refuses (deny-by-default, the safe direction). `sandbox`
    /// preflights every command; attach one with
    /// [`attach_sandbox`](Self::attach_sandbox) — until then, the run
    /// output states the missing enforcement instead of staying silent.
    #[must_use]
    pub fn new<P, A, L>(
        executor: Arc<dyn TerminalExecutor>,
        policy: Arc<P>,
        approval: Arc<A>,
        ledger: Arc<L>,
    ) -> Self
    where
        P: VerdictPolicy + 'static,
        A: ApprovalLedger + 'static,
        L: EffectLedger + 'static,
    {
        Self::from_seams(executor, policy, approval, ledger)
    }

    /// The same assembly over the seam trait objects a resolved slot
    /// already carries (a generic constructor cannot take those on
    /// stable Rust: the `Unsize` bound it would need is not stable).
    pub(crate) fn from_seams(
        executor: Arc<dyn TerminalExecutor>,
        policy: Arc<dyn VerdictPolicy>,
        approval: Arc<dyn ApprovalLedger>,
        ledger: Arc<dyn EffectLedger>,
    ) -> Self {
        Self {
            executor,
            policy,
            approval,
            ledger,
            decider: Mutex::new(None),
            sandbox: Mutex::new(None),
            approval_ttl_ms: APPROVAL_TTL_MS,
        }
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    pub fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.decider
            .lock()
            .expect("run decider lock poisoned")
            .replace(decider);
    }

    /// Mount the sandbox slot every command of this tool must preflight
    /// against, exactly like the optional approval decider. Without it,
    /// no preflight is possible — and the tool says so in its output.
    ///
    /// # Panics
    ///
    /// Panics if the sandbox lock is poisoned.
    pub fn attach_sandbox(&self, sandbox: Arc<dyn SandboxPreflight>) {
        self.sandbox
            .lock()
            .expect("run sandbox lock poisoned")
            .replace(sandbox);
    }

    fn sandbox_slot(&self) -> Option<Arc<dyn SandboxPreflight>> {
        self.sandbox
            .lock()
            .expect("run sandbox lock poisoned")
            .clone()
    }

    /// The visible honesty line for a no-sandbox boot: the command runs
    /// with full host authority and nothing preflighted it. Returned
    /// once per call as the output's suffix line — the absence of
    /// enforcement must be seen, never silent.
    fn absence_note(&self) -> Option<&'static str> {
        self.sandbox_slot()
            .is_none()
            .then_some("[prax] note: no sandbox enforcement mounted")
    }

    fn tool_name() -> NamespacedName {
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: "run".to_owned(),
        }
    }

    /// The guard chain for one session-aware call, honoring the batch's
    /// cancellation token. The only entry: an executor always supplies
    /// the context, and a second entry minting its own token and a
    /// fabricated agent used to exist here (it had no callers, and it
    /// detached its commands from cancellation).
    fn invoke_ctx(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
        let Some(command) = arguments.get("command").and_then(|value| value.as_str()) else {
            return invalid("run requires a `command` string");
        };
        if command.trim().is_empty() {
            return invalid("run requires a non-empty `command` string");
        }
        // ATTACK (hunt): an unbounded model-supplied timeout made the
        // elapsed() check unreachable (u64::MAX) — one call could hold
        // the executor slot forever. A malformed or over-ceiling value
        // is invalid-argument feedback, never a silent fallback that
        // looks like the caller's request was honored.
        let timeout = match arguments.get("timeout_ms") {
            None | Some(serde_json::Value::Null) => DEFAULT_TIMEOUT,
            Some(value) => {
                let Some(millis) = value.as_u64() else {
                    return invalid(&format!(
                        "run: `timeout_ms` must be a non-negative integer of \
                         milliseconds, got {value}"
                    ));
                };
                let requested = Duration::from_millis(millis);
                if requested > MAX_TIMEOUT {
                    return invalid(&format!(
                        "run: `timeout_ms` {millis} exceeds the {} ms ceiling — \
                         split the work or drop the field for the default",
                        MAX_TIMEOUT.as_millis()
                    ));
                }
                requested
            }
        };

        // 1. Permission — the policy verdict decides the door. An `ask`
        //    verdict yields the ledgered approval that dispatch rechecks;
        //    an outright `allow` carries none.
        let name = Self::tool_name();
        let decision = self.policy.decide(&name);
        let sealed = self.policy.seal(decision.clone());
        let approval = match &decision {
            PolicyDecision::Deny { reason } => return refused(reason),
            PolicyDecision::Ask { reason } => {
                match self.ask_approval(&ctx.session, command, reason) {
                    Some(permit) => Some(permit),
                    None => return refused("run call was rejected by the approver"),
                }
            }
            PolicyDecision::Allow => None,
            _ => return refused("policy verdict of an unknown kind"),
        };

        // 2. Dispatch-time revalidation: the policy may have swapped
        //    between the check and this spawn.
        if !self.policy.still_current(&sealed) {
            return refused("the permission policy changed mid-flight; retry the call");
        }

        self.dispatch_and_settle(ctx, command, timeout, approval.as_ref())
    }

    /// Open the ledger transaction, run the command, settle it.
    fn dispatch_and_settle(
        &self,
        ctx: &ToolContext,
        command: &str,
        timeout: Duration,
        approval: Option<&ApprovalPermit>,
    ) -> ToolOutcome {
        // Ledger facts are stamped when they are written. The approval
        // may have waited minutes for a human, so the transaction's
        // clock starts here, not at the call's start.
        let now = now_millis();

        // 3. Dispatch-time approval recheck (contract §6): the ledgered
        //    decision must be a terminal allow for the payload being
        //    dispatched, still unexpired, at the moment of dispatch. The
        //    presented digest is RECOMPUTED from the command about to
        //    run — the ledger compares it against the hash it recorded
        //    durably (`HashMismatch` otherwise); echoing the permit's
        //    own copy back would compare the record with itself and
        //    could never fail on payload grounds. The decider's answer
        //    alone never authorizes anything.
        if let Some(permit) = approval {
            match self.approval.recheck(
                &ctx.session,
                &permit.approval,
                &arguments_hash(command),
                now,
            ) {
                Recheck::Allow => {}
                verdict => {
                    return refused(&format!(
                        "the approval no longer permits this command at \
                         dispatch ({verdict:?}); request it again"
                    ));
                }
            }
        }

        // 4. Checkpoint transaction around the real effect. A refused
        //    open is a pre-dispatch failure: nothing ran. The intent is
        //    attributed to the REAL caller (`ctx.agent`) — the shell key
        //    below stays session-keyed by design, a different concept.
        let transaction = match Transaction::open(
            self.ledger.as_ref(),
            &ctx.session,
            &ctx.agent,
            &arguments_hash(command),
            "builtin/run",
            now,
        ) {
            Ok(transaction) => transaction,
            Err(outcome) => return *outcome,
        };
        // 4.5 Sandbox preflight, BEFORE the dispatch marker: with a
        //    sandbox mounted, every command answers to it first. A
        //    refusal means nothing was ever dispatched — the ledger
        //    reads intent → settled-failed with the sandbox's reason
        //    (`SecurityDenied` semantics), and no process spawns.
        //    Acceptance is kept as the enforcement evidence the success
        //    settlement records below; a missing sandbox is stated in
        //    the output instead of silently enforcing nothing.
        let preflight = match self.sandbox_slot() {
            None => None,
            Some(sandbox) => match sandbox.preflight_command(command) {
                Ok(report) => Some(report),
                Err(refusal) => {
                    let reason = refusal.to_string();
                    let error = Error::SecurityDenied {
                        policy: PolicyRef(format!("sandbox preflight refused: {reason}")),
                    };
                    return transaction.settle_before_dispatch(
                        error,
                        format!(
                            "the sandbox refused this command before dispatch, so nothing \
                             was executed ({reason})"
                        ),
                        "the sandbox-refusal settlement could not be recorded",
                    );
                }
            },
        };
        if let Err(outcome) = transaction.mark_dispatched() {
            return *outcome;
        }

        // 5. The effect itself. The shell context is keyed by the
        //    SESSION: cwd and exports persist across this conversation's
        //    calls, and a fresh random key would throw that away. The
        //    batch token rides along: a mid-command flip kills the
        //    process group (an OBSERVED kill, so the settlement below is
        //    an honest Cancelled — never an UnknownEffect).
        let shell_key = AgentId(ctx.session.0);
        match self
            .executor
            .run_cancellable(&shell_key, command, timeout, &ctx.cancellation)
        {
            Ok(outcome) => {
                let mut status = settle_status(&outcome, timeout);
                stamp_preflight_receipt(&mut status, preflight.as_ref(), outcome.exit_code);
                let settled = status.clone();
                // ATTACK (hunt): this settlement was dropped with
                // `let _ =` — a ledger that refuses the settle left the
                // operation dispatched-forever. Surface it as the
                // honest unknown instead of silently succeeding.
                if let Err(outcome) = transaction.settle(settled) {
                    return *outcome;
                }
                present(&outcome, transaction.permit(), &status, self.absence_note())
            }
            Err(TerminalFailure::Spawn(reason)) => {
                // A spawn that never started is observed-not-dispatched:
                // nothing ran, so the honest settlement is Failed and a
                // retry is safe — never the unknown, which would forbid
                // it.
                transaction.settle_before_dispatch(
                    Error::Internal {
                        cause: Arc::new(std::io::Error::other(format!(
                            "cannot start command: {reason}"
                        ))),
                    },
                    format!(
                        "the command could not start, so nothing was executed \
                         (cannot start command: {reason})"
                    ),
                    "the spawn-failure settlement could not be recorded",
                )
            }
            // The process DID start and its completion was lost —
            // dispatch really may have taken effect, so the honest
            // outcome stays the unknown a retry must not guess past.
            Err(error) => unknown(transaction.permit(), &error.to_string()),
        }
    }

    /// Open the approval request and round it to the attached decider.
    ///
    /// `Some` is the ledgered approval every dispatch rechecks; `None`
    /// means the approver rejected (or could not be asked). Each ledger
    /// fact is stamped with the clock reading taken when it is written,
    /// never one borrowed from the call's start: the gateway's decider
    /// blocks until a human answers, so an allow that arrives after the
    /// request's expiry is decided — and refused — against the time it
    /// arrived.
    fn ask_approval(
        &self,
        session: &SessionId,
        command: &str,
        reason: &str,
    ) -> Option<ApprovalPermit> {
        let decider = self
            .decider
            .lock()
            .expect("run decider lock poisoned")
            .clone()?;
        // No decider is deny-by-default: no human-routing bridge attached.
        // The summary is built ONCE: the ledger records it and the SAME
        // string reaches the decider, so a human approves exactly what
        // the durable record proves was asked.
        let summary = format!("{reason}: `{command}`");
        let request = ApprovalRequest {
            principal: PrincipalId("agent".to_owned()),
            operation_hash: arguments_hash(command),
            summary: summary.clone(),
            expires_after_ms: self.approval_ttl_ms,
        };
        let pending = self.approval.request(session, request, now_millis()).ok()?;
        // The decider sees what the ledger recorded — session, exact
        // operation digest, summary, expiry — never more, never less.
        let asked = decider.decide(&ApprovalAsk {
            session: SessionId(session.0),
            operation_hash: pending.operation_hash.clone(),
            summary,
            expires_at: pending.expires_at.0,
        });
        // AllowOnce is the only permit an approval can grant; everything
        // else collapses to Reject.
        let decision = match asked {
            ApprovalDecision::AllowOnce => ApprovalDecision::AllowOnce,
            _ => ApprovalDecision::Reject,
        };
        let recorded = self
            .approval
            .decide(session, &pending.approval, decision, now_millis());
        if recorded.is_err() || decision != ApprovalDecision::AllowOnce {
            return None;
        }
        Some(ApprovalPermit {
            approval: pending.approval,
        })
    }
}

impl ToolImpl for RunTool {
    fn definition(&self) -> ToolDefinition {
        crate::run_definition().with_scheduling(Scheduling::Exclusive)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        // The executor always carries the session; the approval trail
        // and the shell context both key on it. A session-less call is
        // an invalid way to reach this tool — say exactly that instead
        // of dressing it up as a policy denial.
        invalid(
            "run needs a session context (the executor's session-aware \
             path); it cannot run session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.invoke_ctx(ctx, arguments))
    }

    /// `run` carries its own guard chain (policy → `ask` ⇒ approval →
    /// revalidation), so the executor's gate hands an `Ask` verdict to
    /// IT instead of refusing the call closed.
    fn self_gated(&self) -> bool {
        true
    }
}

/// Record the preflight evidence as the success settlement's checkpoint
/// receipt (kind `"sandbox"`): the ledger then proves the command
/// answered to the mounted sandbox, and WHAT the sandbox said — the M1
/// answer honestly being "not enforced". The observed exit code stays
/// in the evidence so the receipt still proves the outcome.
fn stamp_preflight_receipt(
    status: &mut EffectStatus,
    report: Option<&EnforcementReport>,
    exit_code: Option<i32>,
) {
    let Some(report) = report else {
        return;
    };
    if let EffectStatus::Succeeded { receipt } = status {
        let mut evidence = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
        evidence["exit_code"] = serde_json::json!(exit_code);
        *receipt = Receipt {
            kind: "sandbox".to_owned(),
            evidence,
        };
    }
}

/// Map an engine outcome onto the ledger's settlement vocabulary.
fn settle_status(outcome: &TerminalOutput, timeout: Duration) -> EffectStatus {
    // RT-4: a cancellation is an OBSERVED kill — the process group died
    // under SIGKILL and nothing is in flight, so the honest settlement
    // is a failed Cancelled, never an UnknownEffect.
    if outcome.cancelled {
        return EffectStatus::Failed {
            error: Error::Cancelled {
                cause: CancelCause::Requested,
            },
        };
    }
    if outcome.timed_out {
        return EffectStatus::Failed {
            error: Error::Timeout { after: timeout },
        };
    }
    match outcome.exit_code {
        Some(0) => EffectStatus::Succeeded {
            receipt: Receipt {
                kind: "exit".to_owned(),
                evidence: serde_json::json!({ "code": outcome.exit_code }),
            },
        },
        Some(code) => EffectStatus::Failed {
            error: Error::ExecutionFailed { exit_code: code },
        },
        None => EffectStatus::Failed {
            error: Error::Internal {
                cause: Arc::new(std::io::Error::other("process exited without a status")),
            },
        },
    }
}

/// The agent-shaped presentation: exit code first (the most
/// decision-relevant fact), then a bounded tail of the output, then —
/// when no sandbox is mounted — the one-line statement of that absence.
fn present(
    outcome: &TerminalOutput,
    permit: &EffectPermit,
    status: &EffectStatus,
    note: Option<&str>,
) -> ToolOutcome {
    // A cancellation is an OBSERVED kill: the header names it, because
    // the model reads the header to decide what happened. A bare
    // "killed" (no exit status) stays for everything else.
    let header = if outcome.cancelled {
        "exit: cancelled".to_owned()
    } else {
        format!(
            "exit: {}",
            outcome
                .exit_code
                .map_or_else(|| "killed".to_owned(), |code| code.to_string()),
        )
    };
    let mut output = outcome.output.clone();
    if output.chars().count() > RUN_MAX_CHARS {
        let skipped = output.chars().count() - RUN_MAX_CHARS;
        let tail: String = output.chars().skip(skipped).collect();
        output = format!("…(truncated to last {RUN_MAX_CHARS} chars)\n{tail}");
    }
    let mut body = format!("{header}\n{output}");
    if outcome.timed_out {
        body.push_str("\n(timed out; the process group was killed)");
    }
    if outcome.cancelled {
        body.push_str("\n(cancelled; the command was interrupted)");
    }
    if outcome.truncated {
        body.push_str("\n(output truncated at the terminal engine bound)");
    }
    if let Some(note) = note {
        body.push('\n');
        body.push_str(note);
    }
    match status {
        EffectStatus::Succeeded { .. } => ToolOutcome::Succeeded {
            value: serde_json::json!({
                "exit_code": outcome.exit_code,
                "timed_out": outcome.timed_out,
            }),
            content: vec![ContentBlock::Text { text: body }],
            provenance: run_provenance(permit),
        },
        // RED-TEAM: the failure used to collapse into a vacuous
        // InvalidInput ("command did not succeed") — a non-zero exit is
        // NOT a malformed argument; the settlement's own error (Timeout,
        // ExecutionFailed with the code, Internal) is the honest one.
        EffectStatus::Failed { error } => ToolOutcome::Failed {
            error: error.clone(),
            content: vec![ContentBlock::Text { text: body }],
        },
        // `settle_status` never produces anything else today; a future
        // status kind settles as an internal failure rather than lying.
        _ => ToolOutcome::Failed {
            error: Error::Internal {
                cause: Arc::new(std::io::Error::other("unmapped settlement status")),
            },
            content: vec![ContentBlock::Text { text: body }],
        },
    }
}

fn run_provenance(permit: &EffectPermit) -> Provenance {
    Provenance {
        provider: "builtin".to_owned(),
        operation: Some(prax_contract::session::OperationId(permit.operation.0)),
        policy: Some(PolicyRef("builtin/run".to_owned())),
    }
}

fn refused(reason: &str) -> ToolOutcome {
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
    use prax_approval::approval::ApprovalService;
    use prax_contract::session::SessionStore;
    use prax_contract::terminal::TerminalFailure;
    use prax_contract::tool::CancellationToken;
    use prax_permission_policy::PermissionPolicyService;
    use prax_permission_policy::policy::{Effect, Policy, Rule};
    use prax_sessions::checkpoint::CheckpointPolicyService;
    use prax_sessions::core::{InMemorySink, SessionCore};

    /// A terminal seam that records every command it was asked to run.
    struct RecordingExecutor(Mutex<Vec<String>>);

    impl TerminalExecutor for RecordingExecutor {
        fn run(
            &self,
            _agent: &AgentId,
            command: &str,
            _timeout: Duration,
        ) -> Result<TerminalOutput, TerminalFailure> {
            self.0
                .lock()
                .expect("recorder lock poisoned")
                .push(command.to_owned());
            Ok(TerminalOutput {
                output: String::new(),
                exit_code: Some(0),
                timed_out: false,
                truncated: false,
                cancelled: false,
            })
        }
    }

    /// An approver that takes a moment to answer — the shape of the
    /// gateway's human bridge, which blocks until a person replies.
    struct SlowAllow;

    impl ApprovalDecider for SlowAllow {
        fn decide(&self, _ask: &ApprovalAsk) -> ApprovalDecision {
            std::thread::sleep(Duration::from_millis(5));
            ApprovalDecision::AllowOnce
        }
    }

    /// A `run` tool over in-memory services, asked for approval, whose
    /// requests expire after `ttl_ms`.
    fn asking_tool(ttl_ms: u64, executor: Arc<dyn TerminalExecutor>) -> (RunTool, SessionId) {
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let session = sessions
            .create(None, prax_sessions::core::now_millis())
            .expect("session")
            .id();
        let mut tool = RunTool::new(
            executor,
            Arc::new(PermissionPolicyService {
                policy: Arc::new(Policy::from_rules(
                    vec![Rule::exact("builtin/run", Effect::Ask)],
                    Effect::Deny,
                )),
            }),
            Arc::new(ApprovalService::new(Arc::clone(&sessions))),
            Arc::new(CheckpointPolicyService::new(sessions)),
        );
        tool.approval_ttl_ms = ttl_ms;
        (tool, session)
    }

    /// RED-TEAM: the gateway's decider blocks until a human answers, but
    /// the approval was decided against the clock reading taken when the
    /// call STARTED — so an allow that arrived after the request's
    /// expiry was recorded as allowed and the command dispatched, and
    /// the promised dispatch-time recheck had no caller. Expiry is deny:
    /// a late allow never reaches the shell.
    #[test]
    fn an_approval_granted_after_its_expiry_never_dispatches() {
        let recorder = Arc::new(RecordingExecutor(Mutex::new(Vec::new())));
        let executor: Arc<dyn TerminalExecutor> = Arc::<RecordingExecutor>::clone(&recorder);
        let (tool, session) = asking_tool(0, executor);
        tool.attach_decider(Arc::new(SlowAllow));
        let outcome = tool.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            &serde_json::json!({ "command": "echo late" }),
        );
        assert!(
            matches!(outcome, ToolOutcome::Failed { .. }),
            "a late allow is refused: {outcome:?}"
        );
        assert!(
            recorder
                .0
                .lock()
                .expect("recorder lock poisoned")
                .is_empty(),
            "nothing was dispatched"
        );
    }

    /// The control: an allow that arrives in time dispatches, so the
    /// expiry gate refuses only what it should.
    #[test]
    fn an_approval_granted_in_time_dispatches() {
        let recorder = Arc::new(RecordingExecutor(Mutex::new(Vec::new())));
        let executor: Arc<dyn TerminalExecutor> = Arc::<RecordingExecutor>::clone(&recorder);
        let (tool, session) = asking_tool(APPROVAL_TTL_MS, executor);
        tool.attach_decider(Arc::new(SlowAllow));
        let outcome = tool.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            &serde_json::json!({ "command": "echo in time" }),
        );
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "a timely allow dispatches: {outcome:?}"
        );
        assert_eq!(
            *recorder.0.lock().expect("recorder lock poisoned"),
            vec!["echo in time".to_owned()],
            "the command ran exactly once"
        );
    }

    // ----- round 3: the recheck binds the REQUESTED payload, and the
    // decider sees the ledgered summary -----

    use prax_contract::approval::{DecisionOutcome, PendingApproval};
    use prax_contract::session::{ApprovalEvent, ApprovalOutcome, SessionEventData, Timestamp};

    /// An approval ledger whose pending handle echoes a hash that is NOT
    /// the recorded one: the durable record is the only authority, so a
    /// recheck presenting the permit's own echo back must never pass.
    struct PoisonedEchoLedger {
        recorded: Mutex<Option<String>>,
    }

    impl ApprovalLedger for PoisonedEchoLedger {
        fn request(
            &self,
            _session: &SessionId,
            request: ApprovalRequest,
            now: Timestamp,
        ) -> Result<PendingApproval, String> {
            *self.recorded.lock().expect("recorded lock poisoned") =
                Some(request.operation_hash.clone());
            Ok(PendingApproval {
                approval: ApprovalId(uuid::Uuid::new_v4()),
                // Deliberately wrong: anything that authorizes with this
                // string never consulted the ledger's record.
                operation_hash: "poisoned: not the recorded digest".to_owned(),
                expires_at: Timestamp(now.0 + request.expires_after_ms),
            })
        }

        fn decide(
            &self,
            _session: &SessionId,
            _approval: &ApprovalId,
            _decision: ApprovalDecision,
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
            operation_hash: &str,
            _now: Timestamp,
        ) -> Recheck {
            let recorded = self.recorded.lock().expect("recorded lock poisoned");
            match recorded.as_deref() {
                Some(digest) if digest == operation_hash => Recheck::Allow,
                Some(_) => Recheck::HashMismatch,
                None => Recheck::Unknown,
            }
        }
    }

    /// RED-TEAM: the dispatch-time recheck passed the permit's OWN
    /// `operation_hash` back into the ledger — comparing the record with
    /// itself, so the check could never fail on payload grounds and
    /// nothing bound the approved digest to the payload actually being
    /// dispatched. The recheck must present the digest of the requested
    /// payload, RECOMPUTED at dispatch, for the ledger to compare
    /// against its durable record.
    #[test]
    fn the_dispatch_recheck_presents_the_requested_payload_digest() {
        let recorder = Arc::new(RecordingExecutor(Mutex::new(Vec::new())));
        let executor: Arc<dyn TerminalExecutor> = Arc::<RecordingExecutor>::clone(&recorder);
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let session = sessions
            .create(None, prax_sessions::core::now_millis())
            .expect("session")
            .id();
        let ledger = Arc::new(PoisonedEchoLedger {
            recorded: Mutex::new(None),
        });
        let tool = RunTool::new(
            executor,
            Arc::new(PermissionPolicyService {
                policy: Arc::new(Policy::from_rules(
                    vec![Rule::exact("builtin/run", Effect::Ask)],
                    Effect::Deny,
                )),
            }),
            Arc::clone(&ledger),
            Arc::new(CheckpointPolicyService::new(sessions)),
        );
        tool.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
        let outcome = tool.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            &serde_json::json!({ "command": "echo hi" }),
        );
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "the recheck passes on the recomputed payload digest, not the \
             permit's echo: {outcome:?}"
        );
        assert_eq!(
            *recorder.0.lock().expect("recorder lock poisoned"),
            vec!["echo hi".to_owned()],
            "the approved command dispatched exactly once"
        );
    }

    /// A decider that records the whole ask it saw.
    struct RecordingDecider(Arc<Mutex<Option<ApprovalAsk>>>);

    impl ApprovalDecider for RecordingDecider {
        fn decide(&self, ask: &ApprovalAsk) -> ApprovalDecision {
            *self.0.lock().expect("recording decider lock poisoned") = Some(ask.clone());
            ApprovalDecision::Reject
        }
    }

    /// RED-TEAM: the decider was handed a LOCALLY-BUILT summary
    /// ("run: `cmd`") while the ledger recorded a different string — the
    /// human approved what the tool said, not what the ledger proves was
    /// asked. The summary is built once, ledgered, and the SAME string
    /// reaches the decider.
    #[test]
    fn the_decider_sees_the_ledgered_summary_verbatim() {
        let recorder = Arc::new(RecordingExecutor(Mutex::new(Vec::new())));
        let executor: Arc<dyn TerminalExecutor> = Arc::<RecordingExecutor>::clone(&recorder);
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let session = sessions
            .create(None, prax_sessions::core::now_millis())
            .expect("session")
            .id();
        let tool = RunTool::new(
            executor,
            Arc::new(PermissionPolicyService {
                policy: Arc::new(Policy::from_rules(
                    vec![Rule::exact("builtin/run", Effect::Ask)],
                    Effect::Deny,
                )),
            }),
            Arc::new(ApprovalService::new(Arc::clone(&sessions))),
            Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
        );
        let seen: Arc<Mutex<Option<ApprovalAsk>>> = Arc::new(Mutex::new(None));
        tool.attach_decider(Arc::new(RecordingDecider(Arc::clone(&seen))));
        let outcome = tool.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            &serde_json::json!({ "command": "cargo build" }),
        );
        assert!(
            matches!(outcome, ToolOutcome::Failed { .. }),
            "the recording decider rejects; the ask itself still happened: {outcome:?}"
        );
        let ask = seen
            .lock()
            .expect("recording decider lock poisoned")
            .clone()
            .expect("the decider was asked");
        let ledgered = sessions
            .open(&session)
            .expect("the session opens")
            .events(None)
            .into_iter()
            .find_map(|event| match event.data {
                SessionEventData::Approval(ApprovalEvent::Requested { scope, .. }) => Some(scope.0),
                _ => None,
            })
            .expect("the approval request was ledgered");
        assert_eq!(
            ask.summary, ledgered,
            "the decider saw exactly the ledgered summary"
        );
    }
}
