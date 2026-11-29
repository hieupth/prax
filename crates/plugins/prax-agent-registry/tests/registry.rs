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

/// RED (reopen-bind): `create_for` binds a NEW agent to an EXISTING
/// durable session — the reopened conversation's turns must append
/// THERE, not to a minted one. Red on the default: it refuses.
#[test]
fn create_for_binds_an_agent_to_an_existing_session() {
    let store: Arc<dyn prax_contract::session::SessionStore> =
        Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = store
        .create(None, now_millis())
        .expect("the durable session exists");
    let registry = AgentRegistryService::new(Arc::clone(&store));

    let bound = registry
        .create_for(
            PrincipalId("operator".to_owned()),
            now_millis(),
            &session.id(),
        )
        .expect("the agent binds");
    assert_eq!(
        bound.session,
        session.id(),
        "the agent's canonical session is the EXISTING one"
    );
    let looked_up = registry.get(&bound.id).expect("the agent registers");
    assert_eq!(looked_up.session, session.id(), "the lookup agrees");
}

/// RED (reopen-bind): an unknown session is refused, not bound to a
/// minted stand-in.
#[test]
fn create_for_refuses_an_unknown_session() {
    let registry = registry();
    let unknown = prax_contract::session::SessionId(uuid::Uuid::new_v4());
    let error = registry
        .create_for(PrincipalId("operator".to_owned()), now_millis(), &unknown)
        .expect_err("an unknown session cannot bind");
    assert!(
        matches!(
            error,
            RegistryError::Session(prax_contract::session::SessionError::UnknownSession)
        ),
        "the refusal is the store's unknown-session: {error}"
    );
}
