//! Checkpoint behavior: ordering, barriers, honest classification.

use std::sync::Arc;

use prax_contract::auth::PrincipalId;
use prax_contract::error::PolicyRef;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{OperationEvent, SessionEventData, Timestamp};
use prax_sessions::checkpoint::{CheckpointPolicyService, Evidence};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

fn setup() -> (
    Arc<SessionCore>,
    CheckpointPolicyService,
    prax_contract::session::SessionId,
) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let policy = CheckpointPolicyService::new(Arc::clone(&sessions));
    let session = sessions.create(None, now_millis()).expect("creates");
    (sessions, policy, session.id())
}

fn permit_for(
    policy: &CheckpointPolicyService,
    session: &prax_contract::session::SessionId,
    hash: &str,
) -> prax_sessions::checkpoint::EffectPermit {
    policy
        .begin_effect(
            session,
            hash,
            PrincipalId("alice".to_owned()),
            PolicyRef("policy:1".to_owned()),
            (AgentId(uuid::Uuid::new_v4()), SessionId(session.0)),
            now_millis(),
        )
        .expect("intent records")
}

fn operation_event_at(
    sessions: &Arc<SessionCore>,
    session: &prax_contract::session::SessionId,
    index: usize,
) -> SessionEventData {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .get(index)
        .map(|event| event.data.clone())
        .expect("event exists")
}

#[test]
fn intent_is_committed_before_dispatch_marker() {
    let (sessions, policy, session) = setup();
    let permit = permit_for(&policy, &session, "hash-1");
    policy
        .mark_dispatched(&permit, now_millis())
        .expect("dispatch records");

    let first = operation_event_at(&sessions, &session, 0);
    let second = operation_event_at(&sessions, &session, 1);
    assert!(matches!(
        first,
        SessionEventData::Operation(OperationEvent::Intent { ref input_hash, .. })
            if input_hash == "hash-1"
    ));
    assert!(matches!(
        second,
        SessionEventData::Operation(OperationEvent::Dispatched { .. })
    ));
}

#[test]
fn settlement_is_the_single_terminal_record() {
    let (sessions, policy, session) = setup();
    let permit = permit_for(&policy, &session, "hash-1");
    policy
        .mark_dispatched(&permit, now_millis())
        .expect("dispatch records");
    policy
        .settle(
            &permit,
            prax_contract::error::EffectStatus::Succeeded {
                receipt: prax_contract::error::Receipt {
                    kind: "exit".to_owned(),
                    evidence: serde_json::json!({ "code": 0 }),
                },
            },
            now_millis(),
        )
        .expect("settles");
    let events = sessions.open(&session).expect("opens").events(None);
    assert_eq!(
        events.len(),
        3,
        "intent, dispatched, settled — nothing more"
    );
    assert!(matches!(
        events[2].data,
        SessionEventData::Operation(OperationEvent::Settled { .. })
    ));
}

#[test]
fn classification_is_honest_about_every_crash_point() {
    let (_sessions, policy, _session) = setup();
    // Crash before dispatch: nothing happened.
    assert!(matches!(
        policy.classify(Evidence {
            dispatched: false,
            receipt: None
        }),
        prax_contract::error::EffectStatus::NotStarted
    ));
    // Crash after dispatch without a receipt: uncertain, forever.
    assert!(
        policy
            .classify(Evidence {
                dispatched: true,
                receipt: None
            })
            .is_uncertain()
    );
    // Receipt observed: settled.
    let receipt = prax_contract::error::Receipt {
        kind: "exit".to_owned(),
        evidence: serde_json::json!({ "code": 0 }),
    };
    assert!(matches!(
        policy.classify(Evidence {
            dispatched: true,
            receipt: Some(receipt),
        }),
        prax_contract::error::EffectStatus::Succeeded { .. }
    ));
    let _ = Timestamp(0);
}
