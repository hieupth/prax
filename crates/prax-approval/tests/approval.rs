//! Approval behavior: durable-before-visible, exactly-one decision,
//! expiry-is-deny, dispatch recheck.

use std::sync::Arc;

use prax_approval::approval::{
    ApprovalRequest, ApprovalService, Decision, DecisionOutcome, Recheck,
};
use prax_contract::auth::PrincipalId;
use prax_contract::session::{ApprovalOutcome, SessionEventData, Timestamp};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

/// Copy an approval id (they are Clone, not Copy).
fn same(approval: &prax_contract::approval::ApprovalId) -> prax_contract::approval::ApprovalId {
    prax_contract::approval::ApprovalId(approval.0)
}

fn setup() -> (
    Arc<SessionCore>,
    ApprovalService,
    prax_contract::session::SessionId,
) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let service = ApprovalService::new(Arc::clone(&sessions));
    let session = sessions.create(None, now_millis()).expect("creates");
    (sessions, service, session.id())
}

fn request(hash: &str, ttl_ms: u64) -> ApprovalRequest {
    ApprovalRequest {
        principal: PrincipalId("alice".to_owned()),
        operation_hash: hash.to_owned(),
        summary: format!("effect {hash}"),
        expires_after_ms: ttl_ms,
    }
}

#[test]
fn request_is_auditable_before_deciders_see_it() {
    let (sessions, service, session) = setup();
    let pending = service
        .request(&session, request("h1", 60_000), now_millis())
        .expect("records");
    let events = sessions.open(&session).expect("opens").events(None);
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            SessionEventData::Approval(prax_contract::session::ApprovalEvent::Requested {
                approval, operation_hash, ..
            }) if approval.0 == pending.approval.0 && operation_hash == "h1"
        )),
        "the request is durable before anyone can decide"
    );
}

#[test]
fn racing_deciders_produce_exactly_one_decision() {
    let (_sessions, service, session) = setup();
    let pending = service
        .request(&session, request("h1", 60_000), now_millis())
        .expect("records");
    let first = service
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("first decides");
    let second = service
        .decide(&session, &pending.approval, Decision::Reject, now_millis())
        .expect("second is contained");
    assert!(matches!(
        first,
        DecisionOutcome::Decided {
            outcome: ApprovalOutcome::AllowedOnce
        }
    ));
    assert!(
        matches!(
            second,
            DecisionOutcome::AlreadyDecided {
                outcome: ApprovalOutcome::AllowedOnce
            }
        ),
        "the late reject changes nothing"
    );
}

#[test]
fn expiry_is_deny_even_for_an_allow() {
    let (_sessions, service, session) = setup();
    let pending = service
        .request(&session, request("h1", 1_000), Timestamp(1_000))
        .expect("records");
    let outcome = service
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            Timestamp(5_000),
        )
        .expect("decides");
    assert!(matches!(
        outcome,
        DecisionOutcome::Decided {
            outcome: ApprovalOutcome::Unavailable
        }
    ));
    assert_eq!(
        service.recheck(&same(&pending.approval), "h1", Timestamp(5_000)),
        Recheck::Deny
    );
}

#[test]
fn recheck_binds_the_exact_payload() {
    let (_sessions, service, session) = setup();
    let pending = service
        .request(&session, request("deadbeef", 60_000), now_millis())
        .expect("records");
    service
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("allows");
    assert_eq!(
        service.recheck(&same(&pending.approval), "deadbeef", now_millis()),
        Recheck::Allow
    );
    assert_eq!(
        service.recheck(&same(&pending.approval), "cafef00d", now_millis()),
        Recheck::HashMismatch,
        "a decision for another payload authorizes nothing"
    );
    let stranger = prax_contract::approval::ApprovalId(uuid::Uuid::new_v4());
    assert_eq!(
        service.recheck(&stranger, "deadbeef", now_millis()),
        Recheck::Unknown
    );
}
