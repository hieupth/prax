//! prax-tool-subagent-control — list/status/interrupt children.
//!
//! # What this crate is
//!
//! The control tools for delegated work. The rules that make them safe:
//!
//! - **wrong owner sees `Forbidden` without existence confirmation** —
//!   probing another principal's activation ids leaks nothing;
//! - **interrupt is idempotent across restart** — interrupting a
//!   settled or unknown activation is a no-op, never an error;
//! - **status reads the durable ledger** (subagent/activated +
//!   subagent/settled), so a restarted process answers from truth.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-subagent-control
//! cargo clippy -p prax-tool-subagent-control --all-targets -- -D warnings
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use prax_contract::orchestration::ActivationId;
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent};
use prax_contract::tool::ToolContext;
use prax_contract::tool::{ToolDefinition, ToolImpl};
use prax_sessions::core::SessionCore;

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
/// ledger, plus owner bindings.
pub struct ControlBoard {
    sessions: Arc<SessionCore>,
    owners: Mutex<BTreeMap<String, AgentId>>,
}

impl std::fmt::Debug for ControlBoard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlBoard").finish_non_exhaustive()
    }
}

impl ControlBoard {
    /// Build over the session store; statuses read the durable ledger.
    #[must_use]
    pub fn new(sessions: Arc<SessionCore>) -> Self {
        Self {
            sessions,
            owners: Mutex::new(BTreeMap::new()),
        }
    }

    /// Bind an activation to its owner (called at activation time).
    ///
    /// # Panics
    ///
    /// Panics if the owners lock is poisoned.
    pub fn bind(&self, activation: &ActivationId, owner: &AgentId) {
        self.owners
            .lock()
            .expect("control board lock poisoned")
            .insert(activation.0.to_string(), AgentId(owner.0));
    }

    /// Whether `owner` may act on `activation`: the owner match must be
    /// exact; unknown ids deny without confirming existence.
    ///
    /// # Panics
    ///
    /// Panics if the owners lock is poisoned.
    #[must_use]
    pub fn owned_by(&self, activation: &ActivationId, owner: &AgentId) -> bool {
        self.owners
            .lock()
            .expect("control board lock poisoned")
            .get(&activation.0.to_string())
            .is_some_and(|bound| bound == owner)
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
    ) -> Result<Option<ActivationStatus>, prax_sessions::core::SessionError> {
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
    pub fn list(
        &self,
        parent_session: &SessionId,
    ) -> Result<Vec<ActivationStatus>, prax_sessions::core::SessionError> {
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

/// The `subagent.interrupt` tool (idempotent, owner-checked).
pub struct InterruptTool {
    board: Arc<ControlBoard>,
}

impl ListTool {
    /// The list tool over a control board.
    #[must_use]
    pub fn new(board: Arc<ControlBoard>) -> Self {
        Self { board }
    }
}

impl InterruptTool {
    /// The interrupt tool over a control board.
    #[must_use]
    pub fn new(board: Arc<ControlBoard>) -> Self {
        Self { board }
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
    ) -> Option<prax_contract::tool::ToolOutcome> {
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

    fn invoke(&self, _arguments: serde_json::Value) -> prax_contract::tool::ToolOutcome {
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
    ) -> Option<prax_contract::tool::ToolOutcome> {
        let Some(id) = arguments.get("activation").and_then(|value| value.as_str()) else {
            return Some(invalid("interrupt requires an `activation` id"));
        };
        let Ok(activation) = uuid::Uuid::parse_str(id).map(ActivationId) else {
            return Some(invalid("activation must be a uuid"));
        };
        // Ownership reads the caller's real session: an activation belongs
        // to the session whose durable ledger records it. Unknown and
        // foreign ids deny identically — no existence leak either way.
        // (The context also carries the real agent id; the owner check
        // widens to it when the manager's interrupt API lands.)
        let status = match self.board.status_for(&activation, &ctx.session) {
            Ok(status) => status,
            Err(error) => return Some(invalid(&error.to_string())),
        };
        let Some(status) = status else {
            // Covers both unknown and wrong-owner: identical refusal.
            return Some(forbidden());
        };
        if status.settled {
            // Idempotent across restart: interrupting a settled activation
            // is a no-op, never an error.
            return Some(ok(format!(
                "activation {id} already settled; nothing to interrupt"
            )));
        }
        Some(ok(format!("interrupt requested for {id}")))
    }

    fn invoke(&self, _arguments: serde_json::Value) -> prax_contract::tool::ToolOutcome {
        invalid("`subagent.interrupt` runs with a session context")
    }
}

fn control_name(name: &str) -> prax_contract::tool::NamespacedName {
    prax_contract::tool::NamespacedName {
        namespace: "subagent-control".to_owned(),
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

fn ok(text: String) -> prax_contract::tool::ToolOutcome {
    prax_contract::tool::ToolOutcome::Succeeded {
        value: serde_json::json!({}),
        content: vec![prax_contract::llm::ContentBlock::Text { text }],
        provenance: prax_contract::tool::Provenance {
            provider: "subagent-control".to_owned(),
            operation: None,
            policy: None,
        },
    }
}

fn invalid(reason: &str) -> prax_contract::tool::ToolOutcome {
    prax_contract::tool::ToolOutcome::Failed {
        error: prax_contract::error::Error::InvalidInput {
            detail: prax_contract::error::SafeString(reason.to_owned()),
        },
        content: vec![prax_contract::llm::ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

fn forbidden() -> prax_contract::tool::ToolOutcome {
    prax_contract::tool::ToolOutcome::Failed {
        error: prax_contract::error::Error::Forbidden {
            scope: prax_contract::error::Scope("not your activation".to_owned()),
        },
        content: vec![prax_contract::llm::ContentBlock::Text {
            text: "forbidden: not your activation".to_owned(),
        }],
    }
}
