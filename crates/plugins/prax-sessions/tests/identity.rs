//! Session identity: `create_with_id` materializes exactly the id the
//! caller owns (the delegation ledger names the child session before it
//! exists); a duplicate refuses before anything durable happens.

use std::sync::Arc;

use prax_contract::session::SessionId;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, now_millis};

fn sink() -> Arc<InMemorySink> {
    Arc::new(InMemorySink::new())
}

#[test]
fn create_with_id_materializes_exactly_the_given_id_and_parent() {
    let sessions = SessionCore::new(sink());
    let parent = sessions
        .create(None, now_millis())
        .expect("parent session")
        .id();
    let id = SessionId(uuid::Uuid::new_v4());

    let handle = sessions
        .create_with_id(id.clone(), Some(parent.clone()), now_millis())
        .expect("the caller's id is materialized");

    assert_eq!(handle.id(), id);
    assert_eq!(handle.header().parent_session, Some(parent));
    // The same id reopens onto the same live log.
    assert_eq!(sessions.open(&id).expect("opens").id(), id);
}

/// A duplicate whose log is already live in this process refuses, and
/// the refusal writes nothing — the original log is untouched.
#[test]
fn a_live_duplicate_id_refuses() {
    let sessions = SessionCore::new(sink());
    let id = SessionId(uuid::Uuid::new_v4());
    sessions
        .create_with_id(id.clone(), None, now_millis())
        .expect("first creation");

    let again = sessions.create_with_id(id.clone(), None, now_millis());
    assert!(again.is_err(), "a live duplicate refuses: {again:?}");
    let original = sessions.open(&id).expect("the original still opens");
    assert_eq!(original.id(), id);
    assert_eq!(
        original.events(None).len(),
        0,
        "the refusal wrote no second header"
    );
}

/// A duplicate whose log is durable but not yet live in this process
/// (a fresh core over the same sink) refuses too — a second header
/// would corrupt the replay, whatever the registry happens to hold.
#[test]
fn a_durable_duplicate_id_refuses() {
    let shared: Arc<dyn EventSink> = sink();
    let first = SessionCore::new(Arc::clone(&shared));
    let id = SessionId(uuid::Uuid::new_v4());
    first
        .create_with_id(id.clone(), None, now_millis())
        .expect("first creation");
    drop(first);

    let revived = SessionCore::new(Arc::clone(&shared));
    let again = revived.create_with_id(id.clone(), None, now_millis());
    assert!(again.is_err(), "a durable duplicate refuses: {again:?}");
    // The original log still opens and replays.
    assert_eq!(revived.open(&id).expect("opens").id(), id);
}
