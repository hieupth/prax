//! prax-tool-subagent-control — list/status/interrupt children.
//!
//! # What this crate is
//!
//! The control tools for delegated work. The rules that make them safe:
//!
//! - **ownership denials come from the manager** — the interrupt tool
//!   drives the CONTRACT [`SubagentInterrupt`] seam: it derives the
//!   caller from its own call context and never re-derives ownership,
//!   so unknown and foreign ids deny identically (probing leaks
//!   nothing);
//! - **interrupt is idempotent across restart** — a settled activation
//!   the restarted manager no longer tracks reads the caller's OWN
//!   ledger for the honest no-op; a live-but-untracked activation still
//!   denies, because its token is gone and nothing can be delivered;
//! - **status reads the durable ledger** (subagent/activated +
//!   subagent/settled), so a restarted process answers from truth;
//! - **the tools ride the `tool-subagent` namespace** — the same policy
//!   family that governs `task`, so a policy that carries delegation
//!   carries its control tools.
//!
//! The manager is resolved at apply time through the contract
//! `SubagentManagerSlot` (`prax/subagent-manager`), published by the
//! orchestration plugin — no plugin imports another plugin here.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-subagent-control
//! cargo clippy -p prax-tool-subagent-control --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::orchestration::{ActivationId, InterruptReport, SubagentInterrupt};
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent};
use prax_contract::session::{SessionError, SessionStore, SessionStoreSlot};
use prax_contract::tool::ToolContext;
use prax_contract::tool::{ToolDefinition, ToolImpl};
use prax_contract::tool::{ToolOutcome, ToolRegistrySlot};

/// One activation's visible status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationStatus {
    /// Activation id.
    pub activation: ActivationId,
    /// Whether it settled.
    pub settled: bool,
    /// Child agent + session.
    pub child: (AgentId, SessionId),
}

/// The control state: activations rebuilt from the parent's durable
/// ledger. Ownership is NOT kept here — the manager is the single
/// source of truth for it; the board only answers ledger questions.
pub struct ControlBoard {
    sessions: Arc<dyn SessionStore>,
}

impl std::fmt::Debug for ControlBoard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlBoard").finish_non_exhaustive()
    }
}

impl ControlBoard {
    /// Build over the session store; statuses read the durable ledger.
    #[must_use]
    pub fn new(sessions: Arc<dyn SessionStore>) -> Self {
        Self { sessions }
    }

    /// The activation's status as seen from `parent_session`'s durable
    /// ledger: `None` when that session never activated it — unknown and
    /// foreign ids are indistinguishable here, so refusals leak nothing.
    ///
    /// # Errors
    ///
    /// The session store's failure reading the log.
    pub fn status_for(
        &self,
        activation: &ActivationId,
        parent_session: &SessionId,
    ) -> Result<Option<ActivationStatus>, SessionError> {
        Ok(self
            .list(parent_session)?
            .into_iter()
            .find(|status| status.activation.0 == activation.0))
    }

    /// Every activation in the parent's ledger with its settled flag.
    ///
    /// # Errors
    ///
    /// The session store's failure reading the log.
    pub fn list(&self, parent_session: &SessionId) -> Result<Vec<ActivationStatus>, SessionError> {
        let events = self.sessions.open(parent_session)?.events(None);
        let mut out: Vec<ActivationStatus> = Vec::new();
        for event in &events {
            match &event.data {
                SessionEventData::Subagent(SubagentEvent::Activated {
                    activation, child, ..
                }) => out.push(ActivationStatus {
                    activation: ActivationId(activation.0),
                    settled: false,
                    child: (AgentId(child.0.0), SessionId(child.1.0)),
                }),
                SessionEventData::Subagent(SubagentEvent::Settled { activation, .. }) => {
                    if let Some(status) = out
                        .iter_mut()
                        .find(|status| status.activation.0 == activation.0)
                    {
                        status.settled = true;
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

/// The `subagent.list` tool (owner-scoped by session).
pub struct ListTool {
    board: Arc<ControlBoard>,
}

/// The `subagent.interrupt` tool (idempotent, ownership decided by the
/// manager through the contract seam).
pub struct InterruptTool {
    board: Arc<ControlBoard>,
    manager: Arc<dyn SubagentInterrupt>,
}

impl ListTool {
    /// The list tool over a control board.
    #[must_use]
    pub fn new(board: Arc<ControlBoard>) -> Self {
        Self { board }
    }
}

impl InterruptTool {
    /// The interrupt tool over a control board and the manager seam.
    /// Ownership and delivery live in the MANAGER (single source of
    /// truth); the board only answers the restart-idempotency lookup.
    #[must_use]
    pub fn new(board: Arc<ControlBoard>, manager: Arc<dyn SubagentInterrupt>) -> Self {
        Self { board, manager }
    }
}

impl std::fmt::Debug for ListTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListTool").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for InterruptTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterruptTool").finish_non_exhaustive()
    }
}

impl ToolImpl for ListTool {
    fn definition(&self) -> ToolDefinition {
        list_definition()
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        _arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        match self.board.list(&ctx.session) {
            Ok(statuses) => {
                let lines: Vec<String> = statuses
                    .iter()
                    .map(|status| {
                        format!(
                            "- {} [{}] child {}",
                            status.activation.0,
                            if status.settled { "settled" } else { "live" },
                            status.child.0.0,
                        )
                    })
                    .collect();
                Some(ok(lines.join("\n")))
            }
            Err(error) => Some(invalid(&error.to_string())),
        }
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid("`subagent.list` runs with a session context")
    }
}

impl ToolImpl for InterruptTool {
    fn definition(&self) -> ToolDefinition {
        interrupt_definition()
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let Some(id) = arguments.get("activation").and_then(|value| value.as_str()) else {
            return Some(invalid("interrupt requires an `activation` id"));
        };
        let Ok(activation) = uuid::Uuid::parse_str(id).map(ActivationId) else {
            return Some(invalid("activation must be a uuid"));
        };
        // Ownership and delivery come from the MANAGER, keyed by the
        // REAL caller agent from the context — never re-derived here.
        match self.manager.interrupt(&activation, &ctx.agent) {
            Ok(report) => {
                // The contract's report set is open (`#[non_exhaustive]`)
                // and every variant is a SUCCESS — refusals travel
                // through `Err`. Wording stays variant-honest and
                // neutral for future ones (never claiming a delivery
                // that did not happen).
                let text = match report {
                    InterruptReport::Delivered => format!("interrupt delivered for {id}"),
                    InterruptReport::AlreadySettled => {
                        format!("activation {id} already settled; nothing to interrupt")
                    }
                    _ => format!("interrupt for {id} reported {report:?}"),
                };
                Some(ok(text))
            }
            Err(_) => {
                // The manager refused. Idempotent across restart: a
                // settled activation the restarted manager no longer
                // tracks is still the caller's own settled child — its
                // ledger says so, in the caller's OWN session (a foreign
                // session's ledger never records it, so this fallback
                // cannot soften a denial). Everything else stays the one
                // refusal: unknown, foreign, and live-but-untracked
                // (its token is gone) deny identically.
                match self.board.status_for(&activation, &ctx.session) {
                    Ok(Some(status)) if status.settled => Some(ok(format!(
                        "activation {id} already settled; nothing to interrupt"
                    ))),
                    Ok(_) => Some(forbidden()),
                    Err(error) => Some(invalid(&error.to_string())),
                }
            }
        }
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid("`subagent.interrupt` runs with a session context")
    }
}

fn control_name(name: &str) -> prax_contract::tool::NamespacedName {
    prax_contract::tool::NamespacedName {
        // The shipped policies allow the `tool-subagent/*` family: the
        // control tools ride the same namespace as `task`, so a policy
        // that carries delegation carries its control tools.
        namespace: "tool-subagent".to_owned(),
        name: name.to_owned(),
    }
}

fn list_definition() -> ToolDefinition {
    ToolDefinition::new(
        control_name("list"),
        "List this session's subagent activations with their status",
        serde_json::json!({
            "type": "object",
            "properties": {},
        }),
    )
}

fn interrupt_definition() -> ToolDefinition {
    ToolDefinition::new(
        control_name("interrupt"),
        "Interrupt one of your subagent activations (idempotent; wrong owner denied)",
        serde_json::json!({
            "type": "object",
            "properties": {
                "activation": { "type": "string" },
            },
            "required": ["activation"],
        }),
    )
}

fn ok(text: String) -> ToolOutcome {
    ToolOutcome::Succeeded {
        value: serde_json::json!({}),
        content: vec![prax_contract::llm::ContentBlock::Text { text }],
        provenance: prax_contract::tool::Provenance {
            provider: "subagent-control".to_owned(),
            operation: None,
            policy: None,
        },
    }
}

fn invalid(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: prax_contract::error::Error::InvalidInput {
            detail: prax_contract::error::SafeString(reason.to_owned()),
        },
        content: vec![prax_contract::llm::ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

fn forbidden() -> ToolOutcome {
    ToolOutcome::Failed {
        error: prax_contract::error::Error::Forbidden {
            scope: prax_contract::error::Scope("interrupt refused".to_owned()),
        },
        content: vec![prax_contract::llm::ContentBlock::Text {
            text: "forbidden: interrupt refused for this activation".to_owned(),
        }],
    }
}

/// Failure while registering the control tools.
#[derive(Debug, thiserror::Error)]
#[error("subagent control plugin failed: {0}")]
pub struct ControlToolsError(pub String);

/// Cordis plugin registering the control tools (`tool-subagent/list`,
/// `tool-subagent/interrupt`). Apply after the orchestration plugin:
/// the manager arrives through the CONTRACT `SubagentManagerSlot` it
/// publishes, so this crate never names the orchestration plugin's
/// concrete types.
#[derive(Debug, Clone, Default)]
pub struct ControlToolsPlugin;

/// Prepared input: nothing to seal (services resolve live).
#[derive(Debug, Default)]
pub struct ControlToolsInput;

impl Plugin for ControlToolsPlugin {
    type Config = ();
    type Input = ControlToolsInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ControlToolsError;

    fn prepare(&self, (): ()) -> Result<ControlToolsInput, std::convert::Infallible> {
        Ok(ControlToolsInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(
        &self,
        ctx: Context,
        _input: &ControlToolsInput,
    ) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            ControlToolsError(format!(
                "subagent control needs {what}; apply its plugin first"
            ))
        };
        let registry = ctx
            .try_service::<ToolRegistrySlot>()
            .map_err(|_| missing("a tool registry"))?;
        let manager = ctx
            .try_service::<prax_contract::orchestration::SubagentManagerSlot>()
            .map_err(|_| missing("the subagent manager (prax/subagent-manager)"))?;
        let sessions = ctx
            .try_service::<SessionStoreSlot>()
            .map_err(|_| missing("a session store"))?;
        // The registry seam is the CONTRACT trait: whatever
        // implementation the host mounted under `prax/tool-registry`
        // receives the tools.
        let registry = Arc::clone(&registry.registry);
        let board = Arc::new(ControlBoard::new(Arc::clone(&sessions.store)));
        registry
            .register(Arc::new(ListTool::new(Arc::clone(&board))))
            .map_err(|error| ControlToolsError(error.to_string()))?;
        registry
            .register(Arc::new(InterruptTool::new(
                board,
                Arc::clone(&manager.interrupt),
            )))
            .map_err(|error| ControlToolsError(error.to_string()))?;
        Ok(())
    }
}
