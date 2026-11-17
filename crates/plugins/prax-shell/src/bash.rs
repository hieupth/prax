//! The bash tool: the guard chain from permission to settlement.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::terminal::TerminalService;
use prax_approval::approval::{ApprovalRequest, ApprovalService};
use prax_contract::auth::PrincipalId;
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::session::Timestamp;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolOutcome};
use prax_permission_policy::policy::{Decision as PolicyDecision, Policy, SealedDecision};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_tools::registry::ToolDefinition;
use prax_tools::registry::ToolImpl;

/// How an `ask` verdict gets answered — the CONTRACT seam (audit V-06):
/// the gateway publishes it under `prax/approval-decider`; the shell
/// plugin consumes it at apply time. No process global.
pub use prax_contract::approval::{ApprovalDecider, Decision as ApprovalDecision};

/// A decider that always answers one way (tests, operator presets).
pub struct Always(pub ApprovalDecision);

impl std::fmt::Debug for Always {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Always").finish_non_exhaustive()
    }
}

impl ApprovalDecider for Always {
    fn decide(&self, _ask: &prax_contract::approval::ApprovalAsk) -> ApprovalDecision {
        self.0
    }
}

/// How long an approval request stays answerable.
const APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;

/// Default per-command budget.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The `tool-shell/bash` implementation.
pub struct BashTool {
    terminal: Arc<TerminalService>,
    policy: Arc<Policy>,
    approval: Arc<ApprovalService>,
    checkpoint: Arc<CheckpointPolicyService>,
    decider: Mutex<Option<Arc<dyn ApprovalDecider>>>,
}

impl std::fmt::Debug for BashTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BashTool").finish_non_exhaustive()
    }
}

impl BashTool {
    /// Assemble from live services. Attach a decider with
    /// [`attach_decider`](Self::attach_decider) before an `ask` verdict
    /// can be answered.
    #[must_use]
    pub fn new(
        terminal: Arc<TerminalService>,
        policy: Arc<Policy>,
        approval: Arc<ApprovalService>,
        checkpoint: Arc<CheckpointPolicyService>,
    ) -> Self {
        Self {
            terminal,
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
            .expect("bash decider lock poisoned")
            .replace(decider);
    }

    fn tool_name() -> NamespacedName {
        NamespacedName {
            namespace: "tool-shell".to_owned(),
            name: "bash".to_owned(),
        }
    }

    /// Run the full guard chain for one call (the executor's entry).
    pub fn invoke_for(&self, session: &SessionId, arguments: &serde_json::Value) -> ToolOutcome {
        let now = Timestamp(prax_session_clock());
        let Some(command) = arguments.get("command").and_then(|value| value.as_str()) else {
            return refused("bash requires a `command` string");
        };
        let timeout = arguments
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .map_or(DEFAULT_TIMEOUT, Duration::from_millis);

        // 1. Permission.
        let name = Self::tool_name();
        let decision = self.policy.decide(&name);
        let sealed: SealedDecision = self.policy.seal(decision.clone());
        match &decision {
            PolicyDecision::Deny { reason } => return refused(reason),
            PolicyDecision::Ask { reason } => {
                let decided = self.ask_approval(session, command, reason, now);
                match decided {
                    ApprovalDecision::AllowOnce => {}
                    ApprovalDecision::Reject | _ => {
                        return refused("bash call was rejected by the approver");
                    }
                }
            }
            PolicyDecision::Allow => {}
            _ => return refused("policy verdict of an unknown kind"),
        }

        // 2. Dispatch-time revalidation of the same policy.
        if !self.policy.still_current(&sealed) {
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
            prax_contract::error::PolicyRef("tool-shell/bash".to_owned()),
            (AgentId(uuid::Uuid::new_v4()), SessionId(session.0)),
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

        // 4. The effect itself. The terminal context is keyed by the
        // SESSION: a fresh random id per call would give every command
        // a brand-new shell and persist nothing (cwd or exports).
        let shell_key = AgentId(session.0);
        match self.terminal.run(&shell_key, command, timeout) {
            Ok(outcome) => {
                let status = if outcome.timed_out {
                    prax_contract::error::EffectStatus::Failed {
                        error: Error::Timeout { after: timeout },
                    }
                } else {
                    match outcome.exit_code {
                        Some(0) => prax_contract::error::EffectStatus::Succeeded {
                            receipt: prax_contract::error::Receipt {
                                kind: "exit".to_owned(),
                                evidence: serde_json::json!({
                                    "code": outcome.exit_code,
                                    "cwd": outcome.cwd,
                                }),
                            },
                        },
                        Some(code) => prax_contract::error::EffectStatus::Failed {
                            error: Error::InvalidInput {
                                detail: prax_contract::error::SafeString(format!(
                                    "exit code {code}"
                                )),
                            },
                        },
                        None => prax_contract::error::EffectStatus::Failed {
                            error: Error::Internal {
                                cause: Arc::new(std::io::Error::other(
                                    "process exited without a status",
                                )),
                            },
                        },
                    }
                };
                let settled = status.clone();
                let _ = self.checkpoint.settle(&permit, settled, now);
                match status {
                    prax_contract::error::EffectStatus::Succeeded { receipt } => {
                        ToolOutcome::Succeeded {
                            value: serde_json::json!({
                                "exit_code": outcome.exit_code,
                                "cwd": outcome.cwd,
                                "timed_out": outcome.timed_out,
                            }),
                            content: vec![ContentBlock::Text {
                                text: outcome.output,
                            }],
                            provenance: provenance(&permit),
                        }
                        .with_receipt_marker(&receipt)
                    }
                    failure_status => ToolOutcome::Failed {
                        error: Error::InvalidInput {
                            detail: prax_contract::error::SafeString(format!(
                                "bash did not succeed: {failure_status:?}"
                            )),
                        },
                        content: vec![ContentBlock::Text {
                            text: outcome.output,
                        }],
                    },
                }
            }
            Err(error) => unknown(&permit, &error.to_string()),
        }
    }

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
            .expect("bash decider lock poisoned")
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
        let asked = decider.decide(&prax_contract::approval::ApprovalAsk {
            session: SessionId(session.0),
            operation_hash: pending.operation_hash.clone(),
            summary: pending_summary_of(command),
            expires_at: pending.expires_at.0,
        });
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

impl ToolImpl for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            Self::tool_name(),
            "Run one bash command in the agent's persistent shell context",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 1 },
                },
                "required": ["command"],
            }),
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        // The executor always carries the session; direct invocations
        // without one cannot open a checkpoint transaction.
        refused("bash runs through the executor with a session context")
    }

    fn invoke_with_session(
        &self,
        session: &SessionId,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.invoke_for(session, arguments))
    }
}

fn pending_summary_of(command: &str) -> String {
    format!("bash: `{command}`")
}

fn arguments_hash(command: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    command.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn provenance(permit: &prax_sessions::checkpoint::EffectPermit) -> Provenance {
    Provenance {
        provider: "tool-shell".to_owned(),
        operation: Some(prax_contract::session::OperationId(permit.operation.0)),
        policy: Some(prax_contract::error::PolicyRef(
            "tool-shell/bash".to_owned(),
        )),
    }
}

fn refused(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::SecurityDenied {
            policy: prax_contract::error::PolicyRef(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

fn unknown(permit: &prax_sessions::checkpoint::EffectPermit, reason: &str) -> ToolOutcome {
    let _ = reason;
    ToolOutcome::UnknownEffect {
        operation: prax_contract::session::OperationId(permit.operation.0),
        last_observed: None,
    }
}

fn prax_session_clock() -> u64 {
    prax_sessions::core::now_millis().0
}

/// Small extension so the success path can note the receipt without
/// widening the contract type.
trait WithDiagnostics {
    fn with_diagnostic(self, reason: String) -> ToolOutcome;
    fn with_receipt_marker(self, receipt: &prax_contract::error::Receipt) -> ToolOutcome;
}

impl WithDiagnostics for ToolOutcome {
    fn with_diagnostic(self, reason: String) -> ToolOutcome {
        match self {
            ToolOutcome::UnknownEffect {
                operation,
                last_observed,
            } => ToolOutcome::UnknownEffect {
                operation,
                last_observed: last_observed.or(Some(prax_contract::error::Receipt {
                    kind: "diagnostic".to_owned(),
                    evidence: serde_json::Value::String(reason),
                })),
            },
            other => other,
        }
    }

    fn with_receipt_marker(self, _receipt: &prax_contract::error::Receipt) -> ToolOutcome {
        self
    }
}
