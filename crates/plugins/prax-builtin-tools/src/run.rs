//! `builtin/run` — the ONE gated command executor.
//!
//! Everything the old `tool-shell/bash` and `aci/run` pair did, merged:
//! bash's guard chain (policy → `ask` ⇒ approval → revalidation) and
//! checkpoint ledger, aci/run's agent-shaped presentation (exit code
//! first, bounded tail, honest timeout), and a shell context keyed by
//! SESSION so `cd`/`export` persist across the calls of one
//! conversation — through the contract seam, never naming the engine.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_approval::approval::{ApprovalRequest, ApprovalService};
use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Decision as ApprovalDecision};
use prax_contract::auth::PrincipalId;
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt, SafeString};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, Timestamp};
use prax_contract::terminal::{TerminalExecutor, TerminalOutput};
use prax_contract::tool::{
    NamespacedName, Provenance, Scheduling, ToolDefinition, ToolImpl, ToolOutcome,
};
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::Decision as PolicyDecision;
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
    /// refuses (deny-by-default, the safe direction).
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

    fn tool_name() -> NamespacedName {
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: "run".to_owned(),
        }
    }

    /// Run the full guard chain for one call (the executor's entry).
    pub fn invoke_for(&self, session: &SessionId, arguments: &serde_json::Value) -> ToolOutcome {
        let now = Timestamp(unix_millis());
        let Some(command) = arguments.get("command").and_then(|value| value.as_str()) else {
            return invalid("run requires a `command` string");
        };
        // ATTACK (hunt): an unbounded model-supplied timeout made the
        // elapsed() check unreachable (u64::MAX) — one call could hold
        // the executor slot forever.
        let timeout = arguments
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
            .min(MAX_TIMEOUT);

        // 1. Permission — the policy verdict decides the door.
        let name = Self::tool_name();
        let decision = self.policy.policy.decide(&name);
        let sealed = self.policy.policy.seal(decision.clone());
        match &decision {
            PolicyDecision::Deny { reason } => return refused(reason),
            PolicyDecision::Ask { reason } => {
                if self.ask_approval(session, command, reason, now) != ApprovalDecision::AllowOnce {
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

        self.dispatch_and_settle(session, command, timeout, now)
    }

    /// Open the ledger transaction, run the command, settle it.
    fn dispatch_and_settle(
        &self,
        session: &SessionId,
        command: &str,
        timeout: Duration,
        now: Timestamp,
    ) -> ToolOutcome {
        // 3. Checkpoint transaction around the real effect.
        let permit = match self.checkpoint.begin_effect(
            session,
            &arguments_hash(command),
            PrincipalId("agent".to_owned()),
            PolicyRef("builtin/run".to_owned()),
            (AgentId(session.0), SessionId(session.0)),
            now,
        ) {
            Ok(permit) => permit,
            Err(error) => {
                return ToolOutcome::UnknownEffect {
                    operation: prax_contract::session::OperationId(uuid::Uuid::new_v4()),
                    last_observed: None,
                    // The ledger refused to open the transaction: nothing
                    // ran, and the caller sees the honest diagnostic.
                }
                .with_diagnostic(error.to_string());
            }
        };
        if self.checkpoint.mark_dispatched(&permit, now).is_err() {
            return unknown(&permit, "the dispatch marker could not be recorded");
        }

        // 4. The effect itself. The shell context is keyed by the
        //    SESSION: cwd and exports persist across this conversation's
        //    calls, and a fresh random key would throw that away.
        let shell_key = AgentId(session.0);
        match self.executor.run(&shell_key, command, timeout) {
            Ok(outcome) => {
                let status = settle_status(&outcome, timeout);
                let settled = status.clone();
                // ATTACK (hunt): this settlement was dropped with
                // `let _ =` — a ledger that refuses the settle left the
                // operation dispatched-forever. Surface it as the
                // honest unknown instead of silently succeeding.
                if self.checkpoint.settle(&permit, settled, now).is_err() {
                    return unknown(&permit, "the settlement could not be recorded");
                }
                present(&outcome, &permit, &status)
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
        // and the shell context both key on it.
        refused("run goes through the executor with a session context")
    }

    fn invoke_with_session(
        &self,
        session: &SessionId,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.invoke_for(session, arguments))
    }
}

/// Map an engine outcome onto the ledger's settlement vocabulary.
fn settle_status(outcome: &TerminalOutput, timeout: Duration) -> EffectStatus {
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
            error: Error::InvalidInput {
                detail: SafeString(format!("exit code {code}")),
            },
        },
        None => EffectStatus::Failed {
            error: Error::Internal {
                cause: Arc::new(std::io::Error::other("process exited without a status")),
            },
        },
    }
}

/// The agent-shaped presentation: exit code first (the most
/// decision-relevant fact), then a bounded tail of the output.
fn present(outcome: &TerminalOutput, permit: &EffectPermit, status: &EffectStatus) -> ToolOutcome {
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
    if outcome.truncated {
        body.push_str("\n(output truncated at the terminal engine bound)");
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
        _ => ToolOutcome::Failed {
            error: Error::InvalidInput {
                detail: SafeString("command did not succeed".to_owned()),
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

fn unknown(permit: &EffectPermit, reason: &str) -> ToolOutcome {
    ToolOutcome::UnknownEffect {
        operation: prax_contract::session::OperationId(permit.operation.0),
        last_observed: Some(Receipt {
            kind: "diagnostic".to_owned(),
            evidence: serde_json::Value::String(reason.to_owned()),
        }),
    }
}

/// Hash of the exact payload the approval binds to.
fn arguments_hash(command: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    command.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Wall-clock now in epoch millis.
fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Small extension so the ledger-refusal path can carry its diagnostic
/// without widening the contract type.
trait WithDiagnostics {
    fn with_diagnostic(self, reason: String) -> ToolOutcome;
}

impl WithDiagnostics for ToolOutcome {
    fn with_diagnostic(self, reason: String) -> ToolOutcome {
        match self {
            ToolOutcome::UnknownEffect {
                operation,
                last_observed,
            } => ToolOutcome::UnknownEffect {
                operation,
                last_observed: last_observed.or(Some(Receipt {
                    kind: "diagnostic".to_owned(),
                    evidence: serde_json::Value::String(reason),
                })),
            },
            other => other,
        }
    }
}
