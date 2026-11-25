//! Checkpoint behavior: ordering, barriers, honest classification.

use std::sync::Arc;

use prax_contract::auth::PrincipalId;
use prax_contract::error::PolicyRef;
use prax_contract::session::{AgentId, OperationId, SessionId};
use prax_contract::session::{OperationEvent, SessionEventData, SessionStore, Timestamp};
use prax_sessions::checkpoint::{CheckpointError, CheckpointPolicyService, EffectPermit, Evidence};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

fn setup() -> (
    Arc<dyn SessionStore>,
    CheckpointPolicyService,
    prax_contract::session::SessionId,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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
            None,
            now_millis(),
        )
        .expect("intent records")
}

fn operation_event_at(
    sessions: &Arc<dyn SessionStore>,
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

fn succeeded_status() -> prax_contract::error::EffectStatus {
    prax_contract::error::EffectStatus::Succeeded {
        receipt: prax_contract::error::Receipt {
            kind: "exit".to_owned(),
            evidence: serde_json::json!({ "code": 0 }),
        },
    }
}

fn failed_status() -> prax_contract::error::EffectStatus {
    prax_contract::error::EffectStatus::Failed {
        error: prax_contract::error::Error::InvalidInput {
            detail: prax_contract::error::SafeString("tool exploded".to_owned()),
        },
    }
}

fn settled_events(
    sessions: &Arc<dyn SessionStore>,
    session: &prax_contract::session::SessionId,
) -> Vec<SessionEventData> {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .into_iter()
        .filter(|event| {
            matches!(
                &event.data,
                SessionEventData::Operation(OperationEvent::Settled { .. })
            )
        })
        .map(|event| event.data)
        .collect()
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
        .settle(&permit, succeeded_status(), now_millis())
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

/// A settlement is terminal: a second `settle` for the same operation is
/// refused and the first status stands in the log.
#[test]
fn second_settlement_is_refused_and_the_first_status_stands() {
    let (sessions, policy, session) = setup();
    let permit = permit_for(&policy, &session, "hash-1");
    policy
        .settle(&permit, succeeded_status(), now_millis())
        .expect("the first settlement records");

    let error = policy
        .settle(&permit, failed_status(), now_millis())
        .expect_err("the second settlement is refused");
    assert!(
        matches!(
            error,
            CheckpointError::AlreadySettled { ref operation }
                if operation.0 == permit.operation.0
        ),
        "got {error:?}"
    );
    let settled = settled_events(&sessions, &session);
    assert_eq!(settled.len(), 1, "exactly one settlement lands in the log");
    assert!(
        matches!(
            &settled[0],
            SessionEventData::Operation(OperationEvent::Settled {
                status: prax_contract::error::EffectStatus::Succeeded { .. },
                ..
            })
        ),
        "the first status stands, the refused one never lands: {:?}",
        settled[0]
    );
}

/// A settlement replayed from the log (recorded before this service
/// existed — a restarted process) still refuses a second settlement: the
/// durable log is the memory, not the service's set.
#[test]
fn settlement_replayed_from_the_log_refuses_a_second_settlement() {
    let (sessions, policy, session) = setup();
    let permit = permit_for(&policy, &session, "hash-1");
    policy
        .settle(&permit, succeeded_status(), now_millis())
        .expect("settles");

    // A fresh service instance: nothing settled in its memory.
    let restarted = CheckpointPolicyService::new(Arc::clone(&sessions));
    let error = restarted
        .settle(&permit, failed_status(), now_millis())
        .expect_err("the replayed settlement is respected");
    assert!(
        matches!(error, CheckpointError::AlreadySettled { .. }),
        "got {error:?}"
    );
    assert_eq!(
        settled_events(&sessions, &session).len(),
        1,
        "still exactly one settlement in the log"
    );
}

/// Concurrent settles of one permit settle exactly once — the check and
/// the record are atomic within the service.
#[test]
fn concurrent_settles_settle_exactly_once() {
    let (sessions, policy, session) = setup();
    let permit: EffectPermit = permit_for(&policy, &session, "hash-1");
    let policy = Arc::new(policy);
    let settles: Vec<_> = (0..4)
        .map(|_| {
            let policy = Arc::clone(&policy);
            let permit = permit.clone();
            std::thread::spawn(move || policy.settle(&permit, succeeded_status(), now_millis()))
        })
        .collect();
    let outcomes: Vec<_> = settles
        .into_iter()
        .map(|thread| thread.join().expect("settle joins"))
        .collect();
    let wins = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    assert_eq!(
        wins, 1,
        "exactly one settle call wins, the rest are refused"
    );
    assert_eq!(
        settled_events(&sessions, &session).len(),
        1,
        "exactly one settlement lands in the log"
    );
}

#[test]
fn classification_is_honest_about_every_crash_point() {
    let (_sessions, policy, _session) = setup();
    // The evidence names its operation: the classification must carry
    // THAT identity, never a fabricated one.
    let uuid = uuid::Uuid::new_v4();
    // Crash before dispatch: nothing happened.
    assert!(matches!(
        policy.classify(
            OperationId(uuid),
            Evidence {
                dispatched: false,
                receipt: None
            }
        ),
        prax_contract::error::EffectStatus::NotStarted
    ));
    // Crash after dispatch without a receipt: uncertain, forever — and
    // the uncertainty names the operation the evidence is about.
    let uncertain = policy.classify(
        OperationId(uuid),
        Evidence {
            dispatched: true,
            receipt: None,
        },
    );
    assert!(uncertain.is_uncertain());
    assert!(
        matches!(
            &uncertain,
            prax_contract::error::EffectStatus::UnknownEffect {
                operation: carried,
                ..
            } if carried.0 == uuid
        ),
        "the carried operation is the evidence's own, not a fabricated one: {uncertain:?}"
    );
    // Receipt observed: settled.
    let receipt = prax_contract::error::Receipt {
        kind: "exit".to_owned(),
        evidence: serde_json::json!({ "code": 0 }),
    };
    assert!(matches!(
        policy.classify(
            OperationId(uuid),
            Evidence {
                dispatched: true,
                receipt: Some(receipt),
            }
        ),
        prax_contract::error::EffectStatus::Succeeded { .. }
    ));
    let _ = Timestamp(0);
}
