//! Registry behavior: agents get sessions, commands admit exactly once.

use std::sync::Arc;

use prax_agent_registry::registry::{
    Admission, AdmittedCommand, AgentRegistryService, RegistryError,
};
use prax_contract::auth::{CommandId, PrincipalId};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

fn registry() -> AgentRegistryService {
    AgentRegistryService::new(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))))
}

fn command_for(
    principal: &str,
    agent: &prax_contract::session::AgentId,
    key: &str,
) -> AdmittedCommand {
    AdmittedCommand {
        principal: PrincipalId(principal.to_owned()),
        agent: prax_contract::session::AgentId(agent.0),
        command: CommandId(key.to_owned()),
    }
}

#[test]
fn create_gives_the_agent_its_own_session() {
    let registry = registry();
    let agent = registry
        .create(PrincipalId("alice".to_owned()), now_millis())
        .expect("creates");
    let session = registry.session(&agent.id).expect("session opens");
    assert_eq!(session.id(), agent.session);
}

#[test]
fn same_command_id_admits_exactly_once() {
    let registry = registry();
    let agent = registry
        .create(PrincipalId("alice".to_owned()), now_millis())
        .expect("creates");
    let command = command_for("alice", &agent.id, "cmd-1");
    assert_eq!(
        registry.submit(command.clone()).expect("first"),
        Admission::Admitted
    );
    assert_eq!(
        registry.submit(command).expect("replay"),
        Admission::Duplicate
    );
    assert_eq!(registry.inbox_len(), 1, "replay queued nothing");
    // A different command id still admits.
    assert_eq!(
        registry
            .submit(command_for("alice", &agent.id, "cmd-2"))
            .expect("distinct id"),
        Admission::Admitted
    );
}

#[test]
fn different_principals_do_not_collide_on_command_ids() {
    let registry = registry();
    let agent = registry
        .create(PrincipalId("alice".to_owned()), now_millis())
        .expect("creates");
    registry
        .submit(command_for("alice", &agent.id, "cmd-1"))
        .expect("alice admits");
    assert_eq!(
        registry
            .submit(command_for("bob", &agent.id, "cmd-1"))
            .expect("bob admits too"),
        Admission::Admitted,
        "the idempotency key includes the principal"
    );
}

#[test]
fn unknown_agents_are_refused() {
    let registry = registry();
    let stranger = prax_contract::session::AgentId(uuid::Uuid::new_v4());
    assert!(matches!(
        registry.get(&stranger),
        Err(RegistryError::UnknownAgent)
    ));
    assert!(matches!(
        registry.submit(command_for("alice", &stranger, "x")),
        Err(RegistryError::UnknownAgent)
    ));
}

#[test]
fn drain_empties_the_inbox_oldest_first() {
    let registry = registry();
    let agent = registry
        .create(PrincipalId("alice".to_owned()), now_millis())
        .expect("creates");
    for key in ["a", "b", "c"] {
        registry
            .submit(command_for("alice", &agent.id, key))
            .expect("admits");
    }
    let drained = registry.drain_inbox();
    assert_eq!(
        drained
            .iter()
            .map(|command| command.command.0.clone())
            .collect::<Vec<_>>(),
        vec!["a", "b", "c"],
        "oldest first"
    );
    assert_eq!(registry.inbox_len(), 0, "drain empties");
}
