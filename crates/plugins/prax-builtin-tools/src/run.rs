//! `builtin/run` — the ONE gated command executor.
//!
//! One executor with: a guard chain (policy → `ask` ⇒ approval →
//! revalidation) and checkpoint ledger, agent-shaped presentation
//! (exit code first, bounded tail, honest timeout), and a shell
//! context keyed by SESSION so `cd`/`export` persist across the calls
//! of one conversation — through the contract seam, never naming the
//! engine. When a sandbox is mounted, every command also answers the
//! sandbox preflight before dispatch; when none is, the output says so.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_contract::approval::{
    ApprovalAsk, ApprovalDecider, ApprovalId, ApprovalLedger, Recheck, Risk, Verdict,
};
use prax_contract::background::BackgroundRegistry;
use prax_contract::error::{CancelCause, EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::ledger::{EffectLedger, EffectPermit};
use prax_contract::llm::ContentBlock;
use prax_contract::sandbox::{EnforcementReport, SandboxPreflight};
use prax_contract::session::{AgentId, now_millis};
use prax_contract::terminal::{TerminalExecutor, TerminalFailure, TerminalOutput};
use prax_contract::tool::{
    NamespacedName, Provenance, Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome,
    VerdictPolicy,
};

use crate::effect::{
    APPROVAL_TTL_MS, AskSpec, GuardChain, Transaction, arguments_hash, refused, unknown,
};
use crate::invalid;
use crate::redact::Redactor;

/// Default per-command budget.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Hard ceiling for a model-supplied timeout (10 minutes).
const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// Maximum characters of output returned.
pub(crate) const RUN_MAX_CHARS: usize = 4000;

/// How one dispatched command runs: foreground through the executor
/// seam (bounded by the timeout, cancellable), or as a tracked
/// background task through the registry seam (returns its task id
/// immediately, no timeout, ignores the batch token — surviving the
/// call is the point).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchMode {
    Foreground,
    BackgroundTask,
}

/// A decider that always answers one way (tests, operator presets).
pub struct Always(pub Verdict);

impl std::fmt::Debug for Always {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Always").finish_non_exhaustive()
    }
}

impl ApprovalDecider for Always {
    fn decide(&self, _ask: &ApprovalAsk) -> Verdict {
        self.0
    }
}

/// The `builtin/run` tool.
pub struct RunTool {
    executor: Arc<dyn TerminalExecutor>,
    /// The guard chain (policy → `ask` ⇒ approval → policy-swap
    /// revalidation) shared with write and edit — ONE implementation in
    /// [`crate::effect`], never a second inline copy.
    guard: GuardChain,
    ledger: Arc<dyn EffectLedger>,
    sandbox: Mutex<Option<Arc<dyn SandboxPreflight>>>,
    /// The background-task registry ([`BackgroundRegistry`]): where
    /// `run_in_background` spawns and what `builtin/task_output` reads.
    /// Optional like the sandbox — a stack without the seam (the bwrap
    /// terminal composition, an alternative engine) has no background
    /// execution, and a backgrounded call refuses honestly instead of
    /// silently running in the foreground.
    background: Mutex<Option<Arc<dyn BackgroundRegistry>>>,
    /// The secret redactor ([`crate::redact`]): masks captured
    /// secret-shaped values from the output text and the ledgered ask
    /// summary. `None` until attached — an empty redactor masks nothing,
    /// so tests never redact by accident.
    redactor: Mutex<Option<Arc<Redactor>>>,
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
            guard: GuardChain::new(policy, approval),
            ledger,
            sandbox: Mutex::new(None),
            background: Mutex::new(None),
            redactor: Mutex::new(None),
            approval_ttl_ms: APPROVAL_TTL_MS,
        }
    }

    /// Mount the secret redactor whose captured values are masked from
    /// this tool's output text and ask summaries. Without one, nothing is
    /// captured and nothing is masked (see [`crate::redact`]).
    ///
    /// # Panics
    ///
    /// Panics if the redactor lock is poisoned.
    pub fn attach_redactor(&self, redactor: Arc<Redactor>) {
        self.redactor
            .lock()
            .expect("run redactor lock poisoned")
            .replace(redactor);
    }

    /// The mounted redactor, or an empty one that masks nothing.
    fn redactor(&self) -> Arc<Redactor> {
        self.redactor
            .lock()
            .expect("run redactor lock poisoned")
            .clone()
            .unwrap_or_else(|| Arc::new(Redactor::empty()))
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    pub fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.guard.attach_decider(decider);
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

    /// Mount the background-task registry `run_in_background` spawns
    /// through, exactly like the optional sandbox. Without it, a
    /// backgrounded call refuses before dispatch — it must never
    /// silently degrade into a foreground run the caller expects to
    /// return immediately.
    ///
    /// # Panics
    ///
    /// Panics if the background lock is poisoned.
    pub fn attach_background(&self, registry: Arc<dyn BackgroundRegistry>) {
        self.background
            .lock()
            .expect("run background lock poisoned")
            .replace(registry);
    }

    fn background_slot(&self) -> Option<Arc<dyn BackgroundRegistry>> {
        self.background
            .lock()
            .expect("run background lock poisoned")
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
    /// the context — a second entry minting its own token or
    /// fabricating an agent would detach its commands from
    /// cancellation.
    fn invoke_ctx(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
        let Some(command) = arguments.get("command").and_then(|value| value.as_str()) else {
            return invalid("run requires a `command` string");
        };
        if command.trim().is_empty() {
            return invalid("run requires a non-empty `command` string");
        }
        // ATTACK (hunt): the timeout is ceiling-clamped — an unbounded
        // model-supplied value would make the elapsed() check
        // unreachable (u64::MAX) and let one call hold the executor
        // slot forever. A malformed or over-ceiling value
        // is invalid-argument feedback, never a silent fallback that
        // looks like the caller's request was honored.
        //
        // `run_in_background: true` changes the timeout's SEMANTICS, not
        // its parsing: a background task is meant to outlive every
        // budget (a dev server dies at the default 120 s otherwise), so
        // NO timeout applies to it — `timeout_ms` is parsed (honest
        // feedback on a malformed value) and then ignored, which the
        // schema says.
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
        let background = match arguments.get("run_in_background") {
            None | Some(serde_json::Value::Null) => false,
            Some(value) => {
                let Some(flag) = value.as_bool() else {
                    return invalid(&format!(
                        "run: `run_in_background` must be a boolean, got {value}"
                    ));
                };
                flag
            }
        };

        // 0. Secret redaction capture: a secret-shaped `export KEY=value`
        //    literal in this command is remembered for THIS session, so a
        //    later `echo $KEY` (whose OUTPUT carries the value) redacts.
        //    The policy verdict itself still sees the REAL command (an
        //    allowlist must match what actually runs); only the
        //    ledgered ask summary below is masked.
        let redactor = self.redactor();
        redactor.capture_command(&ctx.session, command);

        // 1–2. Permission — the ARGUMENT-AWARE verdict leg of the shared
        //    guard chain (see [`GuardChain::authorize_call`]): the policy
        //    decides WITH the command in hand (a command-prefix allowlist
        //    config runs those ask-free), an `ask` verdict yields the
        //    ledgered approval dispatch rechecks, and the sealed decision
        //    is revalidated against a mid-flight policy swap. The payload
        //    summary is the command, with captured secret values masked
        //    before it is ledgered for a human; the chain prefixes the
        //    policy's reason. The FE-A5 ask disclosure names what the
        //    call touches (the command's program head, directories
        //    stripped) and rates it with the shipped prefix heuristic.
        let head = command.split_whitespace().next().unwrap_or("");
        let scope = head.rsplit(['/', '\\']).next().unwrap_or(head);
        // FE-A5 risk tier: the MAXIMUM over the line's simple commands —
        // `echo hi; rm -rf target-dir` presents as High even though its
        // head is `echo` (a compound line must not understate its worst
        // part to the deciding human). The split rides the same
        // verdict-policy seam the guard chain already resolves; a policy
        // that does not implement the split keeps the whole-line tier.
        // Presentation only: the ask fires either way and the digest
        // stays the binding.
        let risk = self
            .guard
            .simple_commands(command)
            .iter()
            .map(String::as_str)
            .map(command_risk)
            .max()
            .unwrap_or_else(|| command_risk(command));
        let approval = match self.guard.authorize_call(
            &ctx.session,
            &Self::tool_name(),
            command,
            AskSpec {
                operation_hash: arguments_hash(command),
                payload_summary: format!("`{}`", redactor.redact(Some(&ctx.session), command)),
                scope: scope.to_owned(),
                risk,
                ttl_ms: self.approval_ttl_ms,
            },
        ) {
            Ok(approval) => approval,
            Err(outcome) => return *outcome,
        };

        let mode = if background {
            DispatchMode::BackgroundTask
        } else {
            DispatchMode::Foreground
        };
        self.dispatch_and_settle(ctx, command, timeout, mode, approval.as_ref())
    }

    /// Step 3, the dispatch-time approval recheck (contract §6): the
    /// ledgered decision must be a terminal allow for the payload being
    /// dispatched, still unexpired, at the moment of dispatch. The
    /// presented digest is RECOMPUTED from the command about to run —
    /// the ledger compares it against the hash it recorded durably
    /// (`HashMismatch` otherwise); echoing the permit's own copy back
    /// would compare the record with itself and could never fail on
    /// payload grounds. The decider's answer alone never authorizes
    /// anything.
    fn recheck_at_dispatch(
        &self,
        session: &prax_contract::session::SessionId,
        command: &str,
        approval: Option<&ApprovalId>,
        now: prax_contract::session::Timestamp,
    ) -> Result<(), Box<ToolOutcome>> {
        let Some(approval) = approval else {
            return Ok(());
        };
        match self
            .guard
            .approval()
            .recheck(session, approval, &arguments_hash(command), now)
        {
            Recheck::Allow => Ok(()),
            verdict => Err(Box::new(refused(&format!(
                "the approval no longer permits this command at \
                 dispatch ({verdict:?}); request it again"
            )))),
        }
    }

    /// Open the ledger transaction, run the command, settle it. The
    /// approval id, when the verdict was an `ask`, is rechecked right
    /// here against the RECOMPUTED digest of the command being
    /// dispatched: the decision that authorizes a command is the one in
    /// the ledger, never the decider's in-memory answer.
    fn dispatch_and_settle(
        &self,
        ctx: &ToolContext,
        command: &str,
        timeout: Duration,
        mode: DispatchMode,
        approval: Option<&ApprovalId>,
    ) -> ToolOutcome {
        // Ledger facts are stamped when they are written. The approval
        // may have waited minutes for a human, so the transaction's
        // clock starts here, not at the call's start.
        let now = now_millis();

        // 3. Dispatch-time approval recheck (contract §6): see
        //    [`Self::recheck_at_dispatch`] for what binds the ledgered
        //    decision to the payload about to run.
        if let Err(outcome) = self.recheck_at_dispatch(&ctx.session, command, approval, now) {
            return *outcome;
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
            None,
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
        // 4.6 Background capability check, BEFORE the dispatch marker:
        //    a backgrounded call without the seam refuses like the
        //    sandbox — nothing executed, one honest failed settlement,
        //    and NEVER a silent foreground fallback (the caller asked
        //    for a call that returns immediately; running the command
        //    here would hang the turn and mislead the model).
        let registry = match mode {
            DispatchMode::Foreground => None,
            DispatchMode::BackgroundTask => match self.background_seam(&transaction) {
                Ok(registry) => Some(registry),
                Err(outcome) => return *outcome,
            },
        };
        if let Err(outcome) = transaction.mark_dispatched() {
            return *outcome;
        }

        // 5. The effect itself. The shell context is keyed by the
        //    SESSION (cwd/exports persist across the conversation's
        //    calls). On the foreground path the batch token rides
        //    along: a mid-command flip kills the process group (an
        //    OBSERVED kill, so the settlement is an honest Cancelled).
        //    A background task deliberately ignores the token —
        //    surviving its call is the point; its kill paths are
        //    `task_output`'s kill and the engine's lifetime.
        let shell_key = AgentId(ctx.session.0);
        if let DispatchMode::BackgroundTask = mode {
            let registry = registry.expect("checked above: background implies a registry");
            return self.dispatch_background(
                ctx,
                &transaction,
                &shell_key,
                command,
                &registry,
                preflight.as_ref(),
            );
        }
        match self
            .executor
            .run_cancellable(&shell_key, command, timeout, &ctx.cancellation)
        {
            Ok(outcome) => {
                let mut status = settle_status(&outcome, timeout);
                stamp_preflight_receipt(&mut status, preflight.as_ref(), outcome.exit_code);
                let settled = status.clone();
                // ATTACK (hunt): this settlement must not be dropped
                // with `let _ =` — a ledger refusing the settle would
                // leave the operation dispatched-forever. Surface it as
                // the honest unknown instead of silently succeeding.
                if let Err(outcome) = transaction.settle(settled) {
                    return *outcome;
                }
                present(
                    &outcome,
                    transaction.permit(),
                    &status,
                    self.absence_note(),
                    &self.redactor(),
                    &ctx.session,
                )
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

    /// The `run_in_background` branch: spawn through the registry seam
    /// and settle the SPAWN as the observed effect. The process keeps
    /// RUNNING when this returns — the honest settlement is a Succeeded
    /// whose receipt carries evidence kind `background` and the task id
    /// (the spawn was observed; an `UnknownEffect` would forbid work
    /// the caller can in fact safely continue), and the presentation
    /// names the task id the model polls `builtin/task_output` with.
    /// No timeout applies to a background task; it lives for the
    /// engine's lifetime unless killed.
    fn dispatch_background(
        &self,
        ctx: &ToolContext,
        transaction: &Transaction<'_>,
        shell_key: &AgentId,
        command: &str,
        registry: &Arc<dyn BackgroundRegistry>,
        preflight: Option<&EnforcementReport>,
    ) -> ToolOutcome {
        match registry.spawn(shell_key, command) {
            Ok(task_id) => {
                let status = EffectStatus::Succeeded {
                    receipt: Receipt {
                        kind: "background".to_owned(),
                        evidence: background_evidence(&task_id, preflight),
                    },
                };
                // ATTACK (hunt): a refused settlement after a SUCCESSFUL
                // spawn is the honest unknown — the process runs, the
                // ledger cannot prove it, a retry would double it.
                if let Err(outcome) = transaction.settle(status) {
                    return *outcome;
                }
                present_background(
                    &task_id,
                    transaction.permit(),
                    self.absence_note(),
                    &self.redactor(),
                    &ctx.session,
                )
            }
            Err(reason) => {
                // The task never started (spawn failure or a full
                // registry): nothing executed, so the honest settlement
                // is Failed and a retry is safe — never the unknown.
                transaction.settle_before_dispatch(
                    Error::Internal {
                        cause: Arc::new(std::io::Error::other(reason.to_string())),
                    },
                    format!("the task could not start, so nothing was executed ({reason})"),
                    "the background-spawn-failure settlement could not be recorded",
                )
            }
        }
    }

    /// The resolved background seam, or the honest pre-dispatch
    /// refusal when the stack mounted none: the caller asked for a call
    /// that returns immediately, so silently running the command in
    /// the foreground would hang the turn and mislead the model.
    fn background_seam(
        &self,
        transaction: &Transaction<'_>,
    ) -> Result<Arc<dyn BackgroundRegistry>, Box<ToolOutcome>> {
        match self.background_slot() {
            Some(registry) => Ok(registry),
            None => Err(Box::new(
                transaction.settle_before_dispatch(
                    Error::InvalidInput {
                        detail: prax_contract::error::SafeString(
                            "background execution is not available: no background registry \
                         is mounted"
                                .to_owned(),
                        ),
                    },
                    "background execution is not available: no background registry is \
                 mounted, so nothing was executed; run the command in the \
                 foreground (leave `run_in_background` unset)"
                        .to_owned(),
                    "the background-unavailability settlement could not be recorded",
                ),
            )),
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

/// The background spawn's receipt evidence: the task id (what the model
/// and the ledger both key on) plus the sandbox's report when one
/// answered — the enforcement proof rides in the same receipt the
/// foreground path stamps, under its own key.
fn background_evidence(task_id: &str, report: Option<&EnforcementReport>) -> serde_json::Value {
    let mut evidence = serde_json::json!({ "task_id": task_id });
    if let Some(report) = report {
        evidence["sandbox"] = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
    }
    evidence
}

/// The backgrounded call's presentation: the task id is the headline
/// fact (the model polls `builtin/task_output` with it), then the one
/// line that says NO timeout applies, then — when no sandbox is
/// mounted — the same honesty line the foreground path appends.
fn present_background(
    task_id: &str,
    permit: &EffectPermit,
    note: Option<&str>,
    redactor: &Redactor,
    session: &prax_contract::session::SessionId,
) -> ToolOutcome {
    let mut body = format!(
        "exit: backgrounded\ntask: {task_id}\n(the command runs with NO timeout; \
         poll builtin/task_output with this task id — its `kill: true` stops it)"
    );
    if let Some(note) = note {
        body.push('\n');
        body.push_str(note);
    }
    let body = redactor.redact(Some(session), &body);
    ToolOutcome::Succeeded {
        value: serde_json::json!({ "backgrounded": true, "task_id": task_id }),
        content: vec![ContentBlock::Text {
            text: body.into_owned(),
        }],
        provenance: run_provenance(permit),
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
/// decision-relevant fact), then a bounded tail of the output — with any
/// captured secret value masked before it reaches the transcript — then,
/// when no sandbox is mounted, the one-line statement of that absence.
fn present(
    outcome: &TerminalOutput,
    permit: &EffectPermit,
    status: &EffectStatus,
    note: Option<&str>,
    redactor: &Redactor,
    session: &prax_contract::session::SessionId,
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
    // Secret redaction (pattern-based — see [`crate::redact`]): captured
    // values never reach the transcript, in successes and failures alike.
    let body = redactor.redact(Some(session), &body);
    match status {
        EffectStatus::Succeeded { .. } => ToolOutcome::Succeeded {
            value: serde_json::json!({
                "exit_code": outcome.exit_code,
                "timed_out": outcome.timed_out,
            }),
            content: vec![ContentBlock::Text {
                text: body.into_owned(),
            }],
            provenance: run_provenance(permit),
        },
        // A non-zero exit must not collapse into a vacuous
        // InvalidInput ("command did not succeed") — it is NOT a
        // malformed argument; the settlement's own error (Timeout,
        // ExecutionFailed with the code, Internal) is the honest one.
        EffectStatus::Failed { error } => ToolOutcome::Failed {
            error: error.clone(),
            content: vec![ContentBlock::Text {
                text: body.into_owned(),
            }],
        },
        // `settle_status` never produces anything else today; a future
        // status kind settles as an internal failure rather than lying.
        _ => ToolOutcome::Failed {
            error: Error::Internal {
                cause: Arc::new(std::io::Error::other("unmapped settlement status")),
            },
            content: vec![ContentBlock::Text {
                text: body.into_owned(),
            }],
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

/// The shipped prefix heuristic for ONE simple command: `rm` and
/// `git push` (the program head, any directory component stripped)
/// rate [`Risk::High`], everything else [`Risk::Low`]. A prefix
/// heuristic on purpose — `git -C x push` reads Low, and the
/// operator's policy, not this rating, is what gates dispatch.
/// A compound line rates itself at its worst part: the caller takes
/// the maximum of this over the simple commands
/// ([`VerdictPolicy::simple_commands`]), never the head alone. File
/// effects rate themselves [`Risk::Medium`] at their own ask.
#[must_use]
fn command_risk(command: &str) -> Risk {
    let mut words = command.split_whitespace();
    let Some(head) = words.next() else {
        return Risk::Low;
    };
    let program = head.rsplit(['/', '\\']).next().unwrap_or(head);
    match program {
        "rm" => Risk::High,
        "git" if words.next() == Some("push") => Risk::High,
        _ => Risk::Low,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_approval::approval::ApprovalService;
    use prax_contract::approval::ApprovalRequest;
    use prax_contract::session::{SessionId, SessionStore};
    use prax_contract::terminal::TerminalFailure;
    use prax_contract::tool::CancellationToken;
    use prax_permission_policy::LivePolicy;
    use prax_permission_policy::PermissionPolicyService;
    use prax_permission_policy::policy::{Effect, Policy, Rule};
    use prax_sessions::checkpoint::CheckpointPolicyService;
    use prax_sessions::core::{InMemorySink, SessionCore};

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
                command_risk(command),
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
                command_risk(command),
                Risk::Low,
                "`{command}` carries no prefix warning"
            );
        }
    }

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
        fn decide(&self, _ask: &ApprovalAsk) -> Verdict {
            std::thread::sleep(Duration::from_millis(5));
            Verdict::AllowOnce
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

    /// RED (p0a): the command-prefix allowlist. In a serve posture
    /// (`builtin/run` asks), an allowlisted prefix runs ask-free — NO
    /// decider is attached, so any ask would refuse — while a command
    /// outside the allowlist still asks (and refuses: nobody to ask).
    #[test]
    fn command_prefix_allowlist_skips_the_ask() {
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
            Arc::new(LivePolicy::with_command_prefixes(
                Policy::from_rules(vec![Rule::exact("builtin/run", Effect::Ask)], Effect::Deny),
                vec!["echo ".to_owned()],
            )),
            Arc::new(ApprovalService::new(Arc::clone(&sessions))),
            Arc::new(CheckpointPolicyService::new(sessions)),
        );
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
            "an allowlisted prefix runs ask-free: {outcome:?}"
        );
        let refused_outcome = tool.invoke_ctx(
            &ToolContext {
                session: SessionId(session.0),
                agent: AgentId(session.0),
                cancellation: CancellationToken::new(),
            },
            &serde_json::json!({ "command": "rm -rf /tmp/nothing" }),
        );
        assert!(
            matches!(refused_outcome, ToolOutcome::Failed { .. }),
            "outside the allowlist the ask stands and refuses with \
             nobody to ask: {refused_outcome:?}"
        );
        assert_eq!(
            *recorder.0.lock().expect("recorder lock poisoned"),
            vec!["echo hi".to_owned()],
            "exactly the allowlisted command ran"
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
        tool.attach_decider(Arc::new(Always(Verdict::AllowOnce)));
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
        fn decide(&self, ask: &ApprovalAsk) -> Verdict {
            *self.0.lock().expect("recording decider lock poisoned") = Some(ask.clone());
            Verdict::Reject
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

    /// FE-A5 ask disclosure: the ask a `run` call carries names what it
    /// touches (the command's program head, directories stripped) and
    /// rates it with the shipped prefix heuristic — `rm` High, an
    /// ordinary build Low. Red on old code: `scope`/`risk` did not
    /// exist, and the ask path could not even compile with them.
    #[test]
    fn the_run_ask_carries_scope_and_risk() {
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
        let ctx = ToolContext {
            session: SessionId(session.0),
            agent: AgentId(session.0),
            cancellation: CancellationToken::new(),
        };
        tool.invoke_ctx(&ctx, &serde_json::json!({ "command": "rm -rf ./build" }));
        let ask = seen
            .lock()
            .expect("recording decider lock poisoned")
            .clone();
        let ask = ask.expect("the destructive command asked");
        assert_eq!(ask.scope, "rm", "the scope is the program head: {ask:?}");
        assert_eq!(ask.risk, Risk::High, "rm rates High: {ask:?}");

        tool.invoke_ctx(&ctx, &serde_json::json!({ "command": "/usr/bin/ls -la" }));
        let ask = seen
            .lock()
            .expect("recording decider lock poisoned")
            .clone();
        let ask = ask.expect("the ordinary command asked");
        assert_eq!(
            ask.scope, "ls",
            "a directory component does not hide in the scope: {ask:?}"
        );
        assert_eq!(ask.risk, Risk::Low, "ls carries no prefix warning: {ask:?}");
    }
}
