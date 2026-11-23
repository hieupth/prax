//! Version validation at open: a log written by a different schema
//! version must refuse, never replay silently (BUGS-BACKLOG
//! wire/version — `SESSION_FORMAT_VERSION` was declared the single
//! bump point but nothing checked it).

use std::sync::Arc;

use prax_contract::session::{SESSION_FORMAT_VERSION, SessionId};
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError};

/// Hand-write a log whose header carries `version`, exactly what a
/// foreign build (older or newer schema) would have left in storage.
fn foreign_log(version: u32) -> (Arc<InMemorySink>, SessionId) {
    let sink = Arc::new(InMemorySink::new());
    let id = SessionId(uuid::Uuid::new_v4());
    let header = serde_json::json!({
        "header": {
            "version": version,
            "id": id,
            "created_at": 0,
            "parent_session": null,
        }
    });
    sink.append_lines(id.clone(), &[header.to_string()])
        .expect("writes the foreign log");
    (sink, id)
}

#[test]
fn open_refuses_a_log_from_a_different_schema_version() {
    let (sink, id) = foreign_log(999);
    let core = SessionCore::new(sink);
    let error = core
        .open(&id)
        .expect_err("a version-999 log must refuse, never replay silently");
    match error {
        SessionError::Persistence { detail } => {
            assert!(
                detail.contains("999"),
                "the refusal names the found version: {detail}"
            );
            assert!(
                detail.contains(&SESSION_FORMAT_VERSION.to_string()),
                "the refusal names the expected version: {detail}"
            );
        }
        other => panic!("a persistence refusal with expected vs found, got: {other:?}"),
    }
}

/// The gate exists to name a version mismatch. A foreign-schema log can
/// carry event shapes this build cannot decode, so the check must fire
/// the moment the header is parsed — before any event decode — or the
/// refusal comes out as a misleading wire-shape error instead.
#[test]
fn foreign_version_log_refuses_with_the_version_error_even_with_unknown_event_shapes() {
    let (sink, id) = foreign_log(999);
    sink.append_lines(
        id.clone(),
        &[
            // A tag this build does not know (would decode as an
            // ignorable Unknown).
            r#"{"seq":0,"time":0,"event":"from/the-future","data":{"alien":true}}"#.to_owned(),
            // A known tag whose payload no longer matches this schema
            // (would fail the wire decode outright).
            r#"{"seq":1,"time":0,"event":"turn/start","data":{"alien_shape":true}}"#.to_owned(),
        ],
    )
    .expect("appends the foreign event lines");

    let core = SessionCore::new(sink);
    let error = core.open(&id).expect_err("a version-999 log must refuse");
    match error {
        SessionError::Persistence { detail } => {
            assert!(
                detail.contains("999"),
                "the refusal names the found version: {detail}"
            );
            assert!(
                detail.contains(&SESSION_FORMAT_VERSION.to_string()),
                "the refusal names the expected version: {detail}"
            );
        }
        other => {
            panic!("the version mismatch must be reported before any event decode, got: {other:?}")
        }
    }
}

#[test]
fn open_still_accepts_the_current_schema_version() {
    let (sink, id) = foreign_log(SESSION_FORMAT_VERSION);
    let core = SessionCore::new(sink);
    let handle = core.open(&id).expect("the current version still opens");
    assert_eq!(
        handle.header().version,
        SESSION_FORMAT_VERSION,
        "the opened header is the written header"
    );
}
