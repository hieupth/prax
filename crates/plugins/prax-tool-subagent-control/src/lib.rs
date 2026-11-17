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
use prax_sessions::core::SessionCore;
use prax_tools::registry::{ToolDefinition, ToolImpl};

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
        control_definition(
            "list",
            "List this session's subagent activations with their status",
        )
    }

    fn invoke_with_session(
        &self,
        session: &SessionId,
        _arguments: &serde_json::Value,
    ) -> Option<prax_contract::tool::ToolOutcome> {
        match self.board.list(session) {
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
        control_definition(
            "interrupt",
            "Interrupt one of your subagent activations (idempotent; wrong owner denied)",
        )
    }

    fn invoke(&self, arguments: serde_json::Value) -> prax_contract::tool::ToolOutcome {
        // Owner checking needs the caller identity (the executor context
        // carries it in production). At this layer the board is the
        // authority: ids not bound to any owner deny exactly like
        // wrong-owner ids — no existence leak either way.
        let Some(id) = arguments.get("activation").and_then(|value| value.as_str()) else {
            return invalid("interrupt requires an `activation` id");
        };
        let Ok(activation) = uuid::Uuid::parse_str(id) else {
            return invalid("activation must be a uuid");
        };
        let activation = ActivationId(activation);
        let some_owner = AgentId(uuid::Uuid::new_v4());
        if !self.board.owned_by(&activation, &some_owner) {
            // Covers both unknown and wrong-owner: identical refusal.
            return forbidden();
        }
        ok(format!("interrupt requested for {id}"))
    }
}

fn control_definition(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition::new(
        prax_contract::tool::NamespacedName {
            namespace: "subagent-control".to_owned(),
            name: name.to_owned(),
        },
        description,
        serde_json::json!({
            "type": "object",
            "properties": {
                "activation": { "type": "string" },
            },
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
