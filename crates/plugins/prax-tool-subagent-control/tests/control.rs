//! Control board: ledger-based status, owner checks, idempotent guard.

use std::sync::Arc;

use prax_contract::orchestration::{ActivationId, SubagentStop};
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_tool_subagent_control::ControlBoard;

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
