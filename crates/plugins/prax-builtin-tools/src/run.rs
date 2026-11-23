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

use prax_approval::approval::{ApprovalRequest, ApprovalService};
use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Decision as ApprovalDecision};
use prax_contract::auth::PrincipalId;
use prax_contract::error::{CancelCause, EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, Timestamp};
use prax_contract::terminal::{TerminalExecutor, TerminalOutput};
use prax_contract::tool::{
    CancellationToken, NamespacedName, Provenance, Scheduling, ToolContext, ToolDefinition,
    ToolImpl, ToolOutcome,
};
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::Decision as PolicyDecision;
use prax_sandbox_linux::{EnforcementReport, SandboxError, SandboxService};
use prax_sessions::checkpoint::{CheckpointPolicyService, EffectPermit};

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

/// The `builtin/run` tool.
pub struct RunTool {
    executor: Arc<dyn TerminalExecutor>,
    policy: Arc<PermissionPolicyService>,
    approval: Arc<ApprovalService>,
    checkpoint: Arc<CheckpointPolicyService>,
    decider: Mutex<Option<Arc<dyn ApprovalDecider>>>,
    sandbox: Mutex<Option<Arc<SandboxService>>>,
}

impl std::fmt::Debug for RunTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunTool").finish_non_exhaustive()
    }
}

impl RunTool {
    /// Assemble from the contract executor seam and the live guard
    /// services. `decider` answers `ask` verdicts; attach one with
    /// [`attach_decider`](Self::attach_decider) — until then, `ask`
    /// refuses (deny-by-default, the safe direction). `sandbox`
    /// preflights every command; attach one with
    /// [`attach_sandbox`](Self::attach_sandbox) — until then, the run
    /// output states the missing enforcement instead of staying silent.
    #[must_use]
    pub fn new(
        executor: Arc<dyn TerminalExecutor>,
        policy: Arc<PermissionPolicyService>,
        approval: Arc<ApprovalService>,
        checkpoint: Arc<CheckpointPolicyService>,
    ) -> Self {
        Self {
            executor,
            policy,
            approval,
            checkpoint,
            decider: Mutex::new(None),
            sandbox: Mutex::new(None),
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
    pub fn attach_sandbox(&self, sandbox: Arc<SandboxService>) {
        self.sandbox
            .lock()
            .expect("run sandbox lock poisoned")
            .replace(sandbox);
    }

    fn sandbox_slot(&self) -> Option<Arc<SandboxService>> {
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

    /// LEGACY direct entry (out-of-tree callers): the full guard chain
    /// for one call under a session id. NOT the production entry — the
    /// executor-facing session-aware path
    /// ([`ToolImpl::invoke_with_session`]) is, because it carries the
    /// batch's cancellation token. This one builds a FRESH token, so a
    /// command started here can never be cancelled mid-flight (RT-4's
    /// kill switch does not reach it) and is bounded by its timeout
    /// alone.
    pub fn invoke_for(&self, session: &SessionId, arguments: &serde_json::Value) -> ToolOutcome {
        // Direct entry without a batch: there is no token to honor, so
        // the command is bounded by its timeout alone. The executor's
        // session-aware path (invoke_with_session) carries the real
        // batch token.
        self.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            arguments,
        )
    }

    /// The guard chain for one session-aware call, honoring the batch's
    /// cancellation token.
    fn invoke_ctx(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
        let now = Timestamp(unix_millis());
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

        // 1. Permission — the policy verdict decides the door.
        let name = Self::tool_name();
        let decision = self.policy.policy.decide(&name);
        let sealed = self.policy.policy.seal(decision.clone());
        match &decision {
            PolicyDecision::Deny { reason } => return refused(reason),
            PolicyDecision::Ask { reason } => {
                if self.ask_approval(&ctx.session, command, reason, now)
                    != ApprovalDecision::AllowOnce
                {
                    return refused("run call was rejected by the approver");
                }
            }
            PolicyDecision::Allow => {}
            _ => return refused("policy verdict of an unknown kind"),
        }

        // 2. Dispatch-time revalidation: the policy may have swapped
        //    between the check and this spawn.
        if !self.policy.policy.still_current(&sealed) {
            return refused("the permission policy changed mid-flight; retry the call");
        }

        self.dispatch_and_settle(ctx, command, timeout, now)
    }

    /// Open the ledger transaction, run the command, settle it.
    fn dispatch_and_settle(
        &self,
        ctx: &ToolContext,
        command: &str,
        timeout: Duration,
        now: Timestamp,
    ) -> ToolOutcome {
        // 3. Checkpoint transaction around the real effect.
        let permit = match self.checkpoint.begin_effect(
            &ctx.session,
            &arguments_hash(command),
            PrincipalId("agent".to_owned()),
            PolicyRef("builtin/run".to_owned()),
            (AgentId(ctx.session.0), SessionId(ctx.session.0)),
            now,
        ) {
            Ok(permit) => permit,
            // The ledger refused to open the transaction: nothing ran.
            // `UnknownEffect` would mean "dispatch may have happened"
            // and forbid retry for no reason — a pre-dispatch refusal
            // is an honest failed settlement instead.
            Err(error) => {
                return ToolOutcome::Failed {
                    error: Error::Internal {
                        cause: Arc::new(std::io::Error::other(error.to_string())),
                    },
                    content: vec![ContentBlock::Text {
                        text: format!(
                            "the effect ledger refused to open this run's \
                             transaction ({error}); nothing was executed"
                        ),
                    }],
                };
            }
        };
        // 3.5 Sandbox preflight, BEFORE the dispatch marker: with a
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
                    return settle_sandbox_refusal(&self.checkpoint, &permit, &refusal, now);
                }
            },
        };
        if self.checkpoint.mark_dispatched(&permit, now).is_err() {
            return unknown(&permit, "the dispatch marker could not be recorded");
        }

        // 4. The effect itself. The shell context is keyed by the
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
                if self.checkpoint.settle(&permit, settled, now).is_err() {
                    return unknown(&permit, "the settlement could not be recorded");
                }
                present(&outcome, &permit, &status, self.absence_note())
            }
            Err(error) => unknown(&permit, &error.to_string()),
        }
    }

    /// Open the approval request and round it to the attached decider.
    fn ask_approval(
        &self,
        session: &SessionId,
        command: &str,
        reason: &str,
        now: Timestamp,
    ) -> ApprovalDecision {
        let Some(decider) = self
            .decider
            .lock()
            .expect("run decider lock poisoned")
            .clone()
        else {
            // Deny-by-default: no human-routing bridge attached.
            return ApprovalDecision::Reject;
        };
        let request = ApprovalRequest {
            principal: PrincipalId("agent".to_owned()),
            operation_hash: arguments_hash(command),
            summary: format!("{reason}: `{command}`"),
            expires_after_ms: APPROVAL_TTL_MS,
        };
        let Ok(pending) = self.approval.request(session, request, now) else {
            return ApprovalDecision::Reject;
        };
        // The decider sees what the ledger recorded — session, exact
        // operation digest, summary, expiry — never more, never less.
        let asked = decider.decide(&ApprovalAsk {
            session: SessionId(session.0),
            operation_hash: pending.operation_hash.clone(),
            summary: format!("run: `{command}`"),
            expires_at: pending.expires_at.0,
        });
        // AllowOnce is the only permit an approval can grant; everything
        // else collapses to Reject.
        let decision = match asked {
            ApprovalDecision::AllowOnce => ApprovalDecision::AllowOnce,
            _ => ApprovalDecision::Reject,
        };
        match self
            .approval
            .decide(session, &pending.approval, decision, now)
        {
            Ok(_) => decision,
            Err(_) => ApprovalDecision::Reject,
        }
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

/// Settle a sandbox preflight refusal: the command never dispatched, so
/// the ledger records one failed settlement carrying the sandbox's own
/// reason (mapped to the contract's `SecurityDenied` verdict), and the
/// model is told exactly that — refused before dispatch, nothing ran.
fn settle_sandbox_refusal(
    checkpoint: &Arc<CheckpointPolicyService>,
    permit: &EffectPermit,
    refusal: &SandboxError,
    now: Timestamp,
) -> ToolOutcome {
    let reason = refusal.to_string();
    let error = Error::SecurityDenied {
        policy: PolicyRef(format!("sandbox preflight refused: {reason}")),
    };
    if checkpoint
        .settle(
            permit,
            EffectStatus::Failed {
                error: error.clone(),
            },
            now,
        )
        .is_err()
    {
        return unknown(
            permit,
            "the sandbox-refusal settlement could not be recorded",
        );
    }
    ToolOutcome::Failed {
        error,
        content: vec![ContentBlock::Text {
            text: format!(
                "the sandbox refused this command before dispatch, so nothing \
                 was executed ({reason})"
            ),
        }],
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
    let header = format!(
        "exit: {}",
        outcome
            .exit_code
            .map_or_else(|| "killed".to_owned(), |code| code.to_string()),
    );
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

pub(crate) fn unknown(permit: &EffectPermit, reason: &str) -> ToolOutcome {
    ToolOutcome::UnknownEffect {
        operation: prax_contract::session::OperationId(permit.operation.0),
        last_observed: Some(Receipt {
            kind: "diagnostic".to_owned(),
            evidence: serde_json::Value::String(reason.to_owned()),
        }),
    }
}

/// Hash of the exact payload the approval binds to. FNV-1a (64-bit, a
/// fixed published algorithm): the digest is persisted in the durable
/// ledger and approval events, and std's `DefaultHasher` explicitly
/// does NOT stabilize its algorithm across releases or runs — which
/// would make cross-run audit correlation meaningless.
pub(crate) fn arguments_hash(command: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in command.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// Wall-clock now in epoch millis.
pub(crate) fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
