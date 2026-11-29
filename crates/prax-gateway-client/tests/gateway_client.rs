//! Integration tests: every route and the live SSE stream, against a
//! local HTTP/1.1 mock that speaks exactly what the gateway speaks.

mod common;

use std::time::Duration;

use futures_util::StreamExt;
use prax_contract::approval::Risk;
use prax_contract::session::SessionEvent;
use prax_contract::session::SessionEventData;
use prax_contract::session::SessionSeq;
use prax_contract::session::Timestamp;
use prax_contract::session::TurnId;
use prax_contract::wire;

use prax_gateway_client::ApprovalDecision;
use prax_gateway_client::GatewayClient;
use prax_gateway_client::GatewayError;
use prax_gateway_client::GatewayEvent;
use prax_gateway_client::ModeState;
use prax_gateway_client::SessionEventStream;

use common::MockGateway;
use common::ScriptedResponse;

/// The timeout every wait runs under, so a broken client fails the
/// assertion instead of hanging the suite.
const PATIENCE: Duration = Duration::from_secs(5);

/// One committed wire frame exactly as the gateway renders it: the
/// wire line as `data`, the seq as the SSE id.
fn committed_sse(seq: u64) -> String {
    let event = SessionEvent {
        seq: SessionSeq(seq),
        time: Timestamp(7),
        data: SessionEventData::TurnStart { turn: TurnId(1) },
    };
    let line = wire::to_line(&event).expect("turn/start serializes");
    format!("id: {seq}\ndata: {line}\n\n")
}

/// A transient delta frame exactly as the gateway renders it.
fn delta_sse(turn: u64, step: u64, fragment: &str) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({
            "event": "assistant/delta",
            "data": { "turn": turn, "step": step, "fragment": fragment },
        })
    )
}

/// A gap frame exactly as the gateway renders it.
fn gap_sse(missed: u64, resume: u64) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({ "event": "events/gap", "missed": missed, "resume": resume })
    )
}

/// Consume one stream to its end, under [`PATIENCE`].
async fn collect(stream: SessionEventStream) -> Vec<Result<GatewayEvent, GatewayError>> {
    tokio::time::timeout(PATIENCE, stream.collect::<Vec<_>>())
        .await
        .expect("the stream ends once the mock closes the connection")
}

/// The events of one stream, asserting every item succeeded.
fn ok_events(events: Vec<Result<GatewayEvent, GatewayError>>) -> Vec<GatewayEvent> {
    events
        .into_iter()
        .map(|item| item.expect("every stream item succeeds"))
        .collect()
}

/// The bearer header rides every request when a token is set, and is
/// absent when none is.
#[tokio::test]
async fn bearer_rides_requests_only_when_set() {
    let mock = MockGateway::start(vec![
        ScriptedResponse::json(200, r#"{"session_id":"s-1"}"#),
        ScriptedResponse::json(200, r#"{"session_id":"s-2"}"#),
    ])
    .await;

    GatewayClient::new(mock.url(), Some("s3cret".to_owned()))
        .create_session()
        .await
        .expect("authed call succeeds");
    GatewayClient::new(mock.url(), None)
        .create_session()
        .await
        .expect("unauthed call succeeds");

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "both calls hit the mock");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer s3cret"),
        "the token rides as a bearer credential"
    );
    assert_eq!(
        requests[1].authorization, None,
        "no token, no authorization header"
    );
}

/// A 401 becomes the typed Api error, status and body carried.
#[tokio::test]
async fn a_401_is_a_typed_error_with_status_and_body() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        401,
        r#"{"error":"bad token"}"#,
    )])
    .await;
    let client = GatewayClient::new(mock.url(), Some("wrong".to_owned()));

    let error = client
        .create_session()
        .await
        .expect_err("a 401 is an error");
    match error {
        GatewayError::Api { status, body } => {
            assert_eq!(status, 401, "the status is carried");
            assert!(
                body.contains("bad token"),
                "the body text is carried: {body}"
            );
        }
        other => panic!("a 401 is Api, got {other:?}"),
    }
}

/// `create_session` and `create_agent` read the id fields the gateway
/// mints, and send the empty object body the handlers require.
#[tokio::test]
async fn create_routes_read_the_id_fields() {
    let mock = MockGateway::start(vec![
        ScriptedResponse::json(200, r#"{"session_id":"0f0e-1"}"#),
        ScriptedResponse::json(200, r#"{"agent_id":"a-2"}"#),
    ])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let session = client.create_session().await.expect("session created");
    let agent = client.create_agent().await.expect("agent created");

    assert_eq!(session, "0f0e-1", "the session id is read");
    assert_eq!(agent, "a-2", "the agent id is read");
    let requests = mock.requests();
    assert_eq!(requests[0].method, "POST", "creating posts");
    assert_eq!(requests[1].method, "POST", "creating posts");
    assert_eq!(requests[0].target, "/v1/sessions", "the sessions route");
    assert_eq!(requests[1].target, "/v1/agents", "the agents route");
    for request in &requests {
        assert_eq!(request.body, "{}", "the handlers need an empty object body");
    }
}

/// RED (reopen-bind): `create_agent_for` posts to the session-addressed
/// bind route and reads the agent id back.
#[tokio::test]
async fn create_agent_for_posts_the_bind_route_and_reads_the_agent() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        200,
        r#"{"agent_id":"a-9","session_id":"s-1"}"#,
    )])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let agent = client
        .create_agent_for("s-1")
        .await
        .expect("the agent binds");
    assert_eq!(agent, "a-9", "the agent id is read");
    let requests = mock.requests();
    assert_eq!(requests[0].method, "POST", "binding posts");
    assert_eq!(
        requests[0].target, "/v1/sessions/s-1/agents",
        "the session-addressed bind route"
    );
    assert_eq!(
        requests[0].body, "{}",
        "the handler needs an empty object body"
    );
}

/// `agent_status` reads busy and the session the agent drives.
#[tokio::test]
async fn agent_status_reads_busy_and_session() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        200,
        r#"{"busy":true,"session_id":"s-9"}"#,
    )])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let status = client.agent_status("a-1").await.expect("status read");
    assert!(status.busy, "the busy flag is read as-is");
    assert_eq!(status.session_id, "s-9", "the session id is read");
    let request = &mock.requests()[0];
    assert_eq!(request.method, "GET", "status is read");
    assert_eq!(
        request.target, "/v1/agents/a-1/status",
        "the status route carries the agent id"
    );
}

/// `submit_message` posts command id and text, and reads the receipt.
#[tokio::test]
async fn submit_message_posts_the_body_and_reads_the_receipt() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        200,
        r#"{"admitted":true,"duplicate":false}"#,
    )])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let receipt = client
        .submit_message("a-1", "cmd-1", "hello there")
        .await
        .expect("message admitted");
    assert!(receipt.admitted, "first admission admits");
    assert!(!receipt.duplicate, "first admission is not a duplicate");

    let request = &mock.requests()[0];
    assert_eq!(
        request.target, "/v1/agents/a-1/messages",
        "the messages route"
    );
    let body: serde_json::Value =
        serde_json::from_str(&request.body).expect("the mock captured valid JSON");
    assert_eq!(
        body,
        serde_json::json!({ "command_id": "cmd-1", "text": "hello there" }),
        "the body carries command id and text"
    );
}

/// `cancel_turn` reads the cancelled flag on the cancel route.
#[tokio::test]
async fn cancel_turn_reads_the_flag() {
    let mock =
        MockGateway::start(vec![ScriptedResponse::json(200, r#"{"cancelled":false}"#)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let cancelled = client.cancel_turn("a-1").await.expect("cancel answered");
    assert!(!cancelled, "no turn running reads false");
    assert_eq!(
        mock.requests()[0].target,
        "/v1/agents/a-1/cancel",
        "the cancel route"
    );
}

/// The event page parses wire lines into typed events and reports
/// whether more pages exist.
#[tokio::test]
async fn the_event_page_parses_lines_and_reports_more() {
    let line = wire::to_line(&SessionEvent {
        seq: SessionSeq(3),
        time: Timestamp(7),
        data: SessionEventData::TurnStart { turn: TurnId(1) },
    })
    .expect("turn/start serializes");
    let body = serde_json::json!({ "events": [line], "has_more": true }).to_string();
    let mock = MockGateway::start(vec![ScriptedResponse::json(200, body)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let page = client
        .session_events_json("s-1", Some(2), Some(10))
        .await
        .expect("page read");
    assert_eq!(page.events.len(), 1, "one event on the page");
    assert_eq!(page.events[0].seq, SessionSeq(3), "the seq is typed");
    assert!(page.has_more, "has_more is carried");

    let request = &mock.requests()[0];
    assert_eq!(
        request.target, "/v1/sessions/s-1/events.json?after=2&limit=10",
        "the cursor and limit ride the query"
    );
}

/// `pending_approvals` deserialises the snapshot the gateway advertises.
#[tokio::test]
async fn pending_approvals_deserialises_the_snapshot() {
    let body = serde_json::json!({
        "pending": [{
            "approval": "ask-1",
            "summary": "run echo",
            "expires_at": 123_456,
            "operation_hash": "0123456789abcdef",
            "scope": "echo",
            "risk": "low",
        }],
    })
    .to_string();
    let mock = MockGateway::start(vec![ScriptedResponse::json(200, body)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let pending = client.pending_approvals().await.expect("snapshot read");
    let ask = pending.first().expect("one ask is pending on the snapshot");
    assert_eq!(ask.approval, "ask-1", "the bridge id is read");
    assert_eq!(ask.summary, "run echo", "the summary is read");
    assert_eq!(ask.expires_at, 123_456, "the expiry is read");
    assert_eq!(
        ask.operation_hash, "0123456789abcdef",
        "the operation digest is read"
    );
    assert_eq!(ask.scope, "echo", "the scope is read");
    assert_eq!(ask.risk, Risk::Low, "the risk tier is typed");
}

/// `respond_approval` posts the lowercase decision and reads delivery.
#[tokio::test]
async fn respond_approval_posts_the_decision() {
    let mock = MockGateway::start(vec![
        ScriptedResponse::json(200, r#"{"delivered":true}"#),
        ScriptedResponse::json(200, r#"{"delivered":false}"#),
    ])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let delivered = client
        .respond_approval("ask-1", ApprovalDecision::Allow)
        .await
        .expect("answer delivered");
    assert!(delivered, "delivery is read");
    let delivered = client
        .respond_approval("ask-1", ApprovalDecision::Reject)
        .await
        .expect("second answer answered");
    assert!(!delivered, "a double answer reads false");

    let requests = mock.requests();
    assert_eq!(
        requests[0].target, "/v1/approvals/ask-1/respond",
        "the respond route"
    );
    for (request, decision) in requests.iter().zip(["allow", "reject"]) {
        let body: serde_json::Value = serde_json::from_str(&request.body).expect("captured JSON");
        assert_eq!(
            body,
            serde_json::json!({ "decision": decision }),
            "the decision rides lowercase"
        );
    }
}

/// `set_mode` acknowledges on 200 and refuses with the reason on 400.
#[tokio::test]
async fn set_mode_acknowledges_and_carries_the_refusal() {
    let mock = MockGateway::start(vec![
        ScriptedResponse::json(200, r#"{"mode":"plan"}"#),
        ScriptedResponse::json(
            400,
            r#"{"error":"no mode switch is wired into this gateway"}"#,
        ),
    ])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    client.set_mode("plan").await.expect("the switch lands");
    let error = client
        .set_mode("plan")
        .await
        .expect_err("the unwired switch refuses");
    match error {
        GatewayError::Api { status, body } => {
            assert_eq!(status, 400, "the refusal is a 400");
            assert!(
                body.contains("no mode switch"),
                "the reason text is carried: {body}"
            );
        }
        other => panic!("a 400 refusal is Api, got {other:?}"),
    }
    let body: serde_json::Value =
        serde_json::from_str(&mock.requests()[0].body).expect("captured JSON");
    assert_eq!(
        body,
        serde_json::json!({ "mode": "plan" }),
        "the body is the mode"
    );
}

/// The live stream parses committed, delta, gap, and keep-alive frames
/// into the typed vocabulary.
#[tokio::test]
async fn the_live_stream_parses_the_real_frames() {
    let payload = format!(
        ": keep-alive\n{}{}{}{}",
        committed_sse(0),
        delta_sse(1, 2, "Hel"),
        gap_sse(3, 41),
        committed_sse(1),
    );
    let mock = MockGateway::start(vec![ScriptedResponse::sse(payload)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let stream = client.subscribe("s-1", None).await.expect("subscribed");
    let events = collect(stream).await;

    assert_eq!(events.len(), 4, "keep-alives frame nothing: {events:?}");
    assert!(
        matches!(&events[0], Ok(GatewayEvent::Committed(event)) if event.seq == SessionSeq(0)),
        "the committed frame arrives typed: {:?}",
        events[0]
    );
    assert!(
        matches!(&events[1], Ok(GatewayEvent::Delta(delta))
            if delta.fragment == "Hel" && delta.turn == TurnId(1) && delta.step == prax_contract::session::StepId(2)),
        "the delta arrives typed: {:?}",
        events[1]
    );
    assert!(
        matches!(
            &events[2],
            Ok(GatewayEvent::Gap {
                missed: 3,
                resume: 41
            })
        ),
        "the gap carries missed and resume: {:?}",
        events[2]
    );
    assert!(
        matches!(&events[3], Ok(GatewayEvent::Committed(event)) if event.seq == SessionSeq(1)),
        "the second committed frame arrives: {:?}",
        events[3]
    );
}

/// The same frames delivered in three TCP writes parse to the same
/// events as one write (the transport-level half; the deterministic
/// byte-level proof is the decoder unit test).
#[tokio::test]
async fn a_stream_written_in_three_chunks_parses_like_one_write() {
    let parts = vec![committed_sse(0), delta_sse(1, 1, "he"), gap_sse(2, 0)];
    let split_mock = MockGateway::start(vec![ScriptedResponse::sse_chunked(parts.clone())]).await;
    let whole_mock = MockGateway::start(vec![ScriptedResponse::sse(parts.concat())]).await;

    let client = GatewayClient::at_loopback(split_mock.addr.port(), None);
    let from_split = collect(client.subscribe("s-1", None).await.expect("subscribed")).await;
    let client = GatewayClient::at_loopback(whole_mock.addr.port(), None);
    let from_whole = collect(client.subscribe("s-1", None).await.expect("subscribed")).await;

    assert_eq!(from_split.len(), 3, "every frame parses: {from_split:?}");
    assert_eq!(
        ok_events(from_split),
        ok_events(from_whole),
        "chunking must not change the events"
    );
}

/// The stream tracks the resume cursor, and the reconnect helper
/// re-subscribes from exactly that cursor.
#[tokio::test]
async fn resume_re_subscribes_from_the_last_cursor() {
    let payload = format!(
        "{}{}{}",
        committed_sse(5),
        committed_sse(6),
        committed_sse(7)
    );
    let mock = MockGateway::start(vec![
        ScriptedResponse::sse(payload),
        ScriptedResponse::sse(committed_sse(8)),
    ])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let mut first = client.subscribe("s-1", None).await.expect("subscribed");
    let mut last_committed = None;
    tokio::time::timeout(PATIENCE, async {
        while let Some(item) = first.next().await {
            if let Ok(GatewayEvent::Committed(event)) = item {
                last_committed = Some(event.seq.0);
            }
        }
    })
    .await
    .expect("the first stream ends once the mock closes it");
    assert_eq!(last_committed, Some(7), "the catch-up delivered seq 5..7");
    assert_eq!(
        first.cursor(),
        Some(7),
        "the stream's cursor sits at the last committed seq"
    );
    assert!(
        !mock.requests()[0].target.contains("after="),
        "a cold subscribe sends no cursor"
    );

    let second = client.resume(&first).await.expect("re-subscribed");
    let events = collect(second).await;
    assert_eq!(events.len(), 1, "the resumed catch-up delivered seq 8 only");
    assert!(
        matches!(&events[0], Ok(GatewayEvent::Committed(event)) if event.seq == SessionSeq(8)),
        "the resumed stream continues past the cursor: {:?}",
        events[0]
    );
    assert_eq!(
        mock.requests()[1].target,
        "/v1/sessions/s-1/events?after=7",
        "resume re-subscribes from the last seen cursor"
    );
}

/// A subscribe with an explicit cursor sends it as the after query.
#[tokio::test]
async fn an_explicit_cursor_rides_the_query() {
    let mock = MockGateway::start(vec![ScriptedResponse::sse(committed_sse(42))]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let stream = client.subscribe("s-1", Some(41)).await.expect("subscribed");
    let events = collect(stream).await;
    assert_eq!(events.len(), 1, "the catch-up from 41 delivered seq 42");
    assert_eq!(
        mock.requests()[0].target,
        "/v1/sessions/s-1/events?after=41",
        "the explicit cursor rides the query"
    );
}

/// Frames this build cannot classify surface as `Unknown` and the
/// stream keeps going.
#[tokio::test]
async fn unknown_frames_surface_as_unknown_and_the_stream_continues() {
    let payload = format!(
        "data: {}\n\ndata: not json at all\n\n{}",
        serde_json::json!({ "event": "mode/changed", "mode": "plan" }),
        committed_sse(9),
    );
    let mock = MockGateway::start(vec![ScriptedResponse::sse(payload)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let stream = client.subscribe("s-1", None).await.expect("subscribed");
    let events = collect(stream).await;

    assert_eq!(events.len(), 3, "unknowns do not eat the stream");
    assert!(
        matches!(
            &events[0],
            Ok(GatewayEvent::Unknown { event, data })
                if event.as_deref() == Some("mode/changed")
                    && data == r#"{"event":"mode/changed","mode":"plan"}"#
        ),
        "an unknown inner tag surfaces with its name: {:?}",
        events[0]
    );
    assert!(
        matches!(&events[1], Ok(GatewayEvent::Unknown { data, .. }) if data == "not json at all"),
        "unparseable data surfaces as unknown"
    );
    assert!(
        matches!(&events[2], Ok(GatewayEvent::Committed(event)) if event.seq == SessionSeq(9)),
        "the stream continues after the unknowns"
    );
}

/// Subscribing to an unknown session is the typed 404 the gateway
/// refuses with.
#[tokio::test]
async fn subscribing_to_an_unknown_session_is_a_typed_404() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        404,
        r#"{"error":"unknown agent"}"#,
    )])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let error = client
        .subscribe("s-missing", None)
        .await
        .expect_err("an unknown session refuses");
    match error {
        GatewayError::Api { status, body } => {
            assert_eq!(status, 404, "the gateway maps unknown to 404");
            assert!(
                body.contains("unknown"),
                "the refusal text is carried: {body}"
            );
        }
        other => panic!("a 404 subscribe is Api, got {other:?}"),
    }
}

/// The recent sessions seam reads the gateway's `{"sessions":[…]}`
/// envelope, newest first.
#[tokio::test]
async fn recent_sessions_deserialises_the_newest_first_list() {
    let body = serde_json::json!({
        "sessions": [
            { "id": "s-2", "modified": 200 },
            { "id": "s-1", "modified": 100 },
        ]
    })
    .to_string();
    let mock = MockGateway::start(vec![ScriptedResponse::json(200, body)]).await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let recent = client.recent_sessions().await.expect("recent read");
    assert_eq!(
        recent.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["s-2", "s-1"],
        "the list arrives in gateway order (newest first)"
    );
    assert_eq!(recent[0].modified, 200, "the modified stamp is read");
    assert_eq!(
        mock.requests()[0].target,
        "/v1/sessions",
        "the sessions route (GET lists; the same path takes POST to create)"
    );
}

/// The compaction seam posts to the session and reads the compaction id.
#[tokio::test]
async fn compact_reads_the_compaction_id() {
    let mock =
        MockGateway::start(vec![ScriptedResponse::json(200, r#"{"compaction":"c-1"}"#)]).await;
    // route added by the gateway work
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let compaction = client.compact("s-1").await.expect("compaction asked");
    assert_eq!(compaction, "c-1", "the compaction id is read");
    assert_eq!(
        mock.requests()[0].target,
        "/v1/sessions/s-1/compact",
        "the compact route"
    );
}

/// The trust seam reads the lifted posture; the rewind seam returns the
/// gateway's note.
#[tokio::test]
async fn trust_and_rewind_return_the_note() {
    let mock = MockGateway::start(vec![
        ScriptedResponse::json(200, r#"{"trusted":true,"posture":"workspace trusted"}"#),
        ScriptedResponse::json(200, r#"{"note":"rewound op-1"}"#),
    ])
    .await;
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let posture = client.trust_workspace().await.expect("trusted");
    assert_eq!(posture, "workspace trusted", "the lifted posture is read");
    let note = client.rewind("s-1").await.expect("rewound");
    assert_eq!(note, "rewound op-1", "the rewind note is read");

    let requests = mock.requests();
    assert_eq!(requests[0].target, "/v1/trust", "the trust route");
    assert_eq!(
        requests[1].target, "/v1/sessions/s-1/rewind",
        "the rewind route"
    );
}

/// The mode seam reads the posture: mode, trust, model.
#[tokio::test]
async fn get_mode_reads_the_posture() {
    let mock = MockGateway::start(vec![ScriptedResponse::json(
        200,
        r#"{"mode":"plan","trusted":true,"model":"gpt-x"}"#,
    )])
    .await;
    // route added by the gateway work
    let client = GatewayClient::at_loopback(mock.addr.port(), None);

    let mode = client.get_mode().await.expect("mode read");
    assert_eq!(
        mode,
        ModeState {
            mode: "plan".to_owned(),
            trusted: true,
            model: "gpt-x".to_owned(),
        },
        "the posture is read whole"
    );
    assert_eq!(mock.requests()[0].target, "/v1/mode", "the mode route");
}
