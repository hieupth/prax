//! Approval behavior: durable-before-visible, exactly-one decision,
//! expiry-is-deny, dispatch recheck.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use prax_approval::approval::{
    ApprovalError, ApprovalRequest, ApprovalService, Decision, DecisionOutcome, Recheck,
};
use prax_contract::auth::PrincipalId;
use prax_contract::session::{ApprovalOutcome, SessionEventData, Timestamp};
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};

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
        service.recheck(&session, &same(&pending.approval), "h1", Timestamp(5_000)),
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
        service.recheck(&session, &same(&pending.approval), "deadbeef", now_millis()),
        Recheck::Allow
    );
    assert_eq!(
        service.recheck(&session, &same(&pending.approval), "cafef00d", now_millis()),
        Recheck::HashMismatch,
        "a decision for another payload authorizes nothing"
    );
    let stranger = prax_contract::approval::ApprovalId(uuid::Uuid::new_v4());
    assert_eq!(
        service.recheck(&session, &stranger, "deadbeef", now_millis()),
        Recheck::Unknown
    );
}

/// A sink that refuses the next append, to prove a refused audit write
/// cannot leave a decision recorded without its audit trail.
struct RefusingOnceSink {
    inner: InMemorySink,
    refuse: AtomicBool,
}

impl EventSink for RefusingOnceSink {
    fn append_lines(
        &self,
        session: prax_contract::session::SessionId,
        lines: &[String],
    ) -> Result<(), SessionError> {
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(SessionError::Persistence {
                detail: "forced refusal".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(
        &self,
        session: prax_contract::session::SessionId,
    ) -> Result<Vec<String>, SessionError> {
        self.inner.load_lines(session)
    }
}

/// The audit append commits BEFORE the record: a refused write must
/// leave the request undecided and answerable — a later decide still
/// succeeds, and `recheck` never saw a decision the log cannot prove.
#[test]
fn a_refused_audit_append_leaves_the_request_answerable() {
    let sink = Arc::new(RefusingOnceSink {
        inner: InMemorySink::new(),
        refuse: AtomicBool::new(false),
    });
    let durable: Arc<RefusingOnceSink> = Arc::clone(&sink);
    let sessions = Arc::new(SessionCore::new(durable));
    let service = ApprovalService::new(Arc::clone(&sessions));
    let session = sessions.create(None, now_millis()).expect("creates").id();
    let pending = service
        .request(&session, request("h1", 60_000), now_millis())
        .expect("records");

    // The next write — the decision — is refused by the store.
    sink.refuse.store(true, Ordering::SeqCst);
    let error = service
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect_err("the refused append surfaces");
    assert!(matches!(error, ApprovalError::Session(_)), "got {error:?}");

    // Nothing was decided: the recheck is still pending and the ledger
    // carries no Decided event for this approval.
    assert_eq!(
        service.recheck(&session, &same(&pending.approval), "h1", now_millis()),
        Recheck::Pending,
        "an unledgered decision must not authorize dispatch"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    assert!(
        !events.iter().any(|event| matches!(
            &event.data,
            SessionEventData::Approval(prax_contract::session::ApprovalEvent::Decided { .. })
        )),
        "no Decided event exists"
    );

    // The request is still answerable: the retry decides durably.
    let retry = service
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("the retry decides");
    assert!(matches!(
        retry,
        DecisionOutcome::Decided {
            outcome: ApprovalOutcome::AllowedOnce
        }
    ));
    assert_eq!(
        service.recheck(&session, &same(&pending.approval), "h1", now_millis()),
        Recheck::Allow
    );
}

/// Decisions are durable across a restart: a fresh service over the
/// same store replays the ledger's approval facts on first access, so
/// the recorded terminals still bind — a replayed allow authorizes
/// dispatch, a replayed deny blocks it, nothing can be re-decided, and
/// a request that was still open stays answerable.
#[test]
fn decisions_survive_a_service_restart() {
    let (sessions, service, session) = setup();
    let allowed = service
        .request(&session, request("allow-me", 60_000), now_millis())
        .expect("records");
    service
        .decide(
            &session,
            &allowed.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("allows");
    let rejected = service
        .request(&session, request("deny-me", 60_000), now_millis())
        .expect("records");
    service
        .decide(&session, &rejected.approval, Decision::Reject, now_millis())
        .expect("rejects");

    // The restart: a brand-new service over the SAME session store.
    let restarted = ApprovalService::new(Arc::clone(&sessions));
    assert_eq!(
        restarted.recheck(&session, &same(&allowed.approval), "allow-me", now_millis()),
        Recheck::Allow,
        "the durable allow authorizes dispatch after a restart"
    );
    assert_eq!(
        restarted.recheck(&session, &same(&rejected.approval), "deny-me", now_millis()),
        Recheck::Deny,
        "the durable deny still denies after a restart"
    );
    // Exactly-once survives the replay: a recorded terminal cannot be
    // re-decided, and the recorded outcome — not Unavailable — is what
    // the late caller sees.
    let again = restarted
        .decide(
            &session,
            &allowed.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("contained");
    assert!(
        matches!(
            again,
            DecisionOutcome::AlreadyDecided {
                outcome: ApprovalOutcome::AllowedOnce
            }
        ),
        "the replayed terminal is reported, not Unavailable: {again:?}"
    );

    // A request the old service never got a decision for stays
    // answerable across the restart: a fresh service sees it pending
    // and can still decide it — durably.
    let pending = service
        .request(&session, request("still-open", 60_000), now_millis())
        .expect("records");
    let fresh = ApprovalService::new(Arc::clone(&sessions));
    assert_eq!(
        fresh.recheck(
            &session,
            &same(&pending.approval),
            "still-open",
            now_millis()
        ),
        Recheck::Pending,
        "an undecided request is still pending after a restart"
    );
    let late = fresh
        .decide(
            &session,
            &pending.approval,
            Decision::AllowOnce,
            now_millis(),
        )
        .expect("decides");
    assert!(matches!(
        late,
        DecisionOutcome::Decided {
            outcome: ApprovalOutcome::AllowedOnce
        }
    ));
}
