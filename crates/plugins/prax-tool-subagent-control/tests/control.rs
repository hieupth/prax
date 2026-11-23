//! Control board: ledger-based status, owner checks, idempotent guard.

use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::orchestration::{ActivationId, SubagentStop};
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::ToolOutcome;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_tool_subagent_control::{ControlBoard, InterruptTool, ListTool};

/// One activation, live in `session`'s durable ledger.
fn activate_in(sessions: &SessionCore, session: &SessionId) -> ActivationId {
    let activation = ActivationId(uuid::Uuid::new_v4());
    sessions
        .open(session)
        .expect("opens")
        .append(
            vec![SessionEventData::Subagent(SubagentEvent::Activated {
                activation: ActivationId(activation.0),
                parent: AgentId(uuid::Uuid::new_v4()),
                child: (
                    AgentId(uuid::Uuid::new_v4()),
                    SessionId(uuid::Uuid::new_v4()),
                ),
            })],
            now_millis(),
        )
        .expect("appends");
    activation
}

/// The model-visible text a settled outcome carries (both success and
/// failure).
fn model_text(outcome: &ToolOutcome) -> String {
    let content = match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content,
        other => panic!("expected a settled outcome, got {other:?}"),
    };
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under a throwaway agent and token.
fn ctx_for(session: &SessionId) -> prax_contract::tool::ToolContext {
    prax_contract::tool::ToolContext {
        session: SessionId(session.0),
        agent: AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

#[test]
fn list_reads_settled_flags_from_the_durable_ledger() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let board = ControlBoard::new(Arc::clone(&sessions));

    let a1 = ActivationId(uuid::Uuid::new_v4());
    let a2 = ActivationId(uuid::Uuid::new_v4());
    let handle = sessions.open(&session).expect("opens");
    handle
        .append(
            vec![
                SessionEventData::Subagent(SubagentEvent::Activated {
                    activation: ActivationId(a1.0),
                    parent: AgentId(uuid::Uuid::new_v4()),
                    child: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                }),
                SessionEventData::Subagent(SubagentEvent::Activated {
                    activation: ActivationId(a2.0),
                    parent: AgentId(uuid::Uuid::new_v4()),
                    child: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                }),
                SessionEventData::Subagent(SubagentEvent::Settled {
                    activation: ActivationId(a1.0),
                    stop: SubagentStop::Completed,
                }),
            ],
            now_millis(),
        )
        .expect("appends");

    let statuses = board.list(&session).expect("lists");
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().any(|s| s.activation.0 == a1.0 && s.settled));
    assert!(
        statuses
            .iter()
            .any(|s| s.activation.0 == a2.0 && !s.settled)
    );
}

#[test]
fn wrong_owner_is_denied_without_existence_confirmation() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let board = ControlBoard::new(sessions);
    let activation = ActivationId(uuid::Uuid::new_v4());
    let owner = AgentId(uuid::Uuid::new_v4());
    let stranger = AgentId(uuid::Uuid::new_v4());
    board.bind(&activation, &owner);
    assert!(board.owned_by(&activation, &owner));
    assert!(!board.owned_by(&activation, &stranger), "stranger denied");
    let unknown = ActivationId(uuid::Uuid::new_v4());
    assert!(
        !board.owned_by(&unknown, &owner),
        "unknown ids deny identically (no existence leak)"
    );
}

#[test]
fn list_schema_declares_no_arguments() {
    let board = ControlBoard::new(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    let definition = ListTool::new(Arc::new(board)).definition();
    assert_eq!(definition.name.name, "list");
    let properties = definition
        .parameters
        .get("properties")
        .and_then(|value| value.as_object())
        .expect("an object schema with properties");
    assert!(
        properties.is_empty(),
        "`subagent.list` reads no arguments, so none may be advertised: {properties:?}"
    );
}

#[test]
fn interrupt_schema_requires_the_activation_it_reads() {
    let board = ControlBoard::new(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    let definition = InterruptTool::new(Arc::new(board)).definition();
    assert_eq!(definition.name.name, "interrupt");
    let properties = definition
        .parameters
        .get("properties")
        .and_then(|value| value.as_object())
        .expect("an object schema with properties");
    assert!(
        properties.contains_key("activation"),
        "the invoke reads `activation`, so the schema declares it: {properties:?}"
    );
    assert_eq!(
        definition
            .parameters
            .get("required")
            .and_then(|value| value.as_array())
            .map(std::vec::Vec::len),
        Some(1),
        "`activation` is mandatory: {definition:?}"
    );
}

#[test]
fn interrupt_denies_activations_outside_the_callers_session() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let owner_session = sessions.create(None, now_millis()).expect("session").id();
    let stranger_session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &owner_session);
    let tool = InterruptTool::new(Arc::new(ControlBoard::new(Arc::clone(&sessions))));
    let arguments = serde_json::json!({ "activation": activation.0.to_string() });

    let owned = tool
        .invoke_with_session(&ctx_for(&owner_session), &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(owned, ToolOutcome::Succeeded { .. }),
        "the owning session may interrupt a live child: {owned:?}"
    );

    let foreign = tool
        .invoke_with_session(&ctx_for(&stranger_session), &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(
            foreign,
            ToolOutcome::Failed {
                error: Error::Forbidden { .. },
                ..
            }
        ),
        "a foreign session is denied: {foreign:?}"
    );

    let unknown_arguments = serde_json::json!({ "activation": uuid::Uuid::new_v4().to_string() });
    let unknown = tool
        .invoke_with_session(&ctx_for(&owner_session), &unknown_arguments)
        .expect("session-aware execution");
    assert!(
        matches!(
            unknown,
            ToolOutcome::Failed {
                error: Error::Forbidden { .. },
                ..
            }
        ),
        "an unknown id is denied: {unknown:?}"
    );
    assert_eq!(
        model_text(&foreign),
        model_text(&unknown),
        "foreign and unknown deny identically (no existence leak)"
    );
}

#[test]
fn interrupt_of_a_settled_activation_is_a_noop_success() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &session);
    sessions
        .open(&session)
        .expect("opens")
        .append(
            vec![SessionEventData::Subagent(SubagentEvent::Settled {
                activation: ActivationId(activation.0),
                stop: SubagentStop::Completed,
            })],
            now_millis(),
        )
        .expect("appends");

    let tool = InterruptTool::new(Arc::new(ControlBoard::new(sessions)));
    let arguments = serde_json::json!({ "activation": activation.0.to_string() });
    let settled = tool
        .invoke_with_session(&ctx_for(&session), &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(settled, ToolOutcome::Succeeded { .. }),
        "interrupting a settled activation is a no-op, never an error: {settled:?}"
    );
    assert!(
        model_text(&settled).contains("already settled"),
        "the no-op says so, it does not claim an interrupt was delivered: {}",
        model_text(&settled)
    );
}

#[test]
fn interrupt_without_a_session_refuses_instead_of_fabricating_ownership() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &session);
    let tool = InterruptTool::new(Arc::new(ControlBoard::new(sessions)));
    let outcome = tool.invoke(serde_json::json!({ "activation": activation.0.to_string() }));
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                ..
            }
        ),
        "no session context means no ownership check at all, not a fabricated one: {outcome:?}"
    );
}
