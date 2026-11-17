//! prax-tool-shell — the model-facing `bash` tool.
//!
//! # What this crate is
//!
//! The `tool-shell/bash` capability: the model's one door into a shell,
//! and every guard sits on that door in a fixed order:
//!
//! ```text
//! permission (allow/ask/deny) → [ask ⇒ approval] → recheck →
//! checkpoint intent → dispatch → terminal run → settled
//! ```
//!
//! - **denied or unanswered** ⇒ `NotStarted` (nothing ran);
//! - **the run's fate is always recorded** — every call settles through
//!   the checkpoint ledger with its exit-code receipt; a timeout settles
//!   as a *failure we caused*, not an unknown; only a spawn-side error we
//!   cannot classify settles as `UnknownEffect`;
//! - **output is bounded** by the terminal engine (256 KiB) — the model
//!   never receives a firehose.
//!
//! Approval in M1 is answered by an injected [`ApprovalDecider`] — tests
//! decide instantly, the gateway (later) rounds the request to a human.
//!
//! # Reading order
//!
//! 1. `bash` — `BashTool`, `ApprovalDecider`, the guard chain
//! 2. this module — the Cordis wiring (spawn after tools/terminal/…)
//!
//! # Quick tour
//!
//! ```
//! use std::sync::Arc;
//! use prax_contract::tool::{NamespacedName, ToolOutcome};
//! use prax_permission_policy::policy::{Policy, Effect, Rule};
//! use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
//! use prax_sessions::checkpoint::CheckpointPolicyService;
//! use prax_approval::approval::ApprovalService;
//! use prax_shell::terminal::TerminalService;
//! use prax_shell::bash::{ApprovalDecision, BashTool, Always};
//!
//! let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
//! let session = sessions.create(None, now_millis()).expect("session");
//! let policy = Policy::from_rules(
//!     vec![Rule::exact("tool-shell/bash", Effect::Allow)],
//!     Effect::Deny,
//! );
//! let tool = BashTool::new(
//!     Arc::new(TerminalService::default()),
//!     Arc::new(policy),
//!     Arc::new(ApprovalService::new(Arc::clone(&sessions))),
//!     Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
//! );
//! let outcome = tool.invoke_for(
//!     &session.id(),
//!     &serde_json::json!({ "command": "echo hi" }),
//! );
//! assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-shell
//! cargo clippy -p prax-tool-shell --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use crate::terminal::TerminalService;
use cordis_core::{Context, Plugin};
use prax_approval::approval::ApprovalService;
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::SessionCore;
use prax_tools::registry::ToolRegistryService;

use crate::bash::{ApprovalDecider, BashTool};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-shell plugin failed: {0}")]
pub struct ToolShellPluginError(pub String);

/// Cordis plugin registering `tool-shell/bash` into the tool registry.
/// Resolve after `tools`, `terminal`, `permission-policy`, `approval`,
/// `session`, and `checkpoint-policy` — the tool is assembled at apply
/// time from the live services.
#[derive(Clone)]
pub struct ToolShellPlugin {
    decider: Option<Arc<dyn ApprovalDecider>>,
}

/// Prepared input: the decider, sealed before admission.
pub struct ToolShellInput {
    decider: Option<Arc<dyn ApprovalDecider>>,
}

impl std::fmt::Debug for ToolShellPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolShellPlugin").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ToolShellInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolShellInput").finish_non_exhaustive()
    }
}

impl ToolShellPlugin {
    /// Register bash with a decider for `ask` outcomes.
    #[must_use]
    pub fn new(decider: Arc<dyn ApprovalDecider>) -> Self {
        Self {
            decider: Some(decider),
        }
    }

    /// Register bash without an instance decider: `ask` outcomes are
    /// answered by the contract slot `prax/approval-decider` the
    /// gateway publishes during host boot (this plugin applies AFTER
    /// that, so the ordering holds — no process global, audit V-06).
    /// Nothing published ⇒ reject (the safe default).
    #[must_use]
    pub fn deferred() -> Self {
        Self { decider: None }
    }
}

impl Plugin for ToolShellPlugin {
    type Config = ();
    type Input = ToolShellInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolShellPluginError;

    fn prepare(&self, (): ()) -> Result<ToolShellInput, std::convert::Infallible> {
        Ok(ToolShellInput {
            decider: self.decider.clone(),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ToolShellInput) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            ToolShellPluginError(format!("tool-shell needs {what}; spawn its plugin first"))
        };
        let registry = ctx
            .try_service::<ToolRegistryService>()
            .map_err(|_| missing("the tool registry"))?;
        let terminal = ctx
            .try_service::<TerminalService>()
            .map_err(|_| missing("a terminal engine"))?;
        let _sessions = ctx
            .try_service::<SessionCore>()
            .map_err(|_| missing("a session store"))?;
        let policy = ctx
            .try_service::<prax_permission_policy::PermissionPolicyService>()
            .map_err(|_| missing("a permission policy"))?;
        let approval = ctx
            .try_service::<ApprovalService>()
            .map_err(|_| missing("an approval service"))?;
        let checkpoint = ctx
            .try_service::<CheckpointPolicyService>()
            .map_err(|_| missing("a checkpoint policy"))?;

        let tool = Arc::new(BashTool::new(
            terminal,
            Arc::clone(&policy.policy),
            approval,
            checkpoint,
        ));
        // Instance deciders win (tests, presets); otherwise consume the
        // gateway's published bridge — ordering is safe because the
        // gateway plugin applies during host boot and THIS runs
        // post-boot (audit V-06: the static global is gone).
        let decider = input.decider.clone().or_else(|| {
            ctx.try_service::<prax_contract::approval::ApprovalDeciderService>()
                .ok()
                .map(|service| std::sync::Arc::clone(&service.decider))
        });
        if let Some(decider) = decider {
            tool.attach_decider(decider);
        }
        let _registration = registry
            .register(tool)
            .map_err(|error| ToolShellPluginError(error.to_string()))?;
        Ok(())
    }
}
