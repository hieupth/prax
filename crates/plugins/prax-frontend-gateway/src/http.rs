//! The HTTP surface: routes, auth, SSE streams.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tower_http::cors::{AllowOrigin, CorsLayer};

use prax_contract::auth::CommandId;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::wire;

use crate::state::{ApprovalAnswer, ApprovalNotice, GatewayError, GatewayState};
use prax_contract::session::SessionError;

/// The assembled axum router (a newtype so callers never depend on axum
/// types beyond serving).
#[derive(Debug)]
pub struct GatewayRouter {
    /// The inner router.
    pub inner: Router,
}

/// Build the gateway router over `state`.
#[must_use]
pub fn router(state: Arc<GatewayState>) -> GatewayRouter {
    let auth_token = state.token.clone();
    let protected = Router::new()
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}/agents", post(bind_agent_to_session))
        .route("/v1/agents", post(create_agent))
        .route("/v1/agents/{id}/status", get(agent_status))
        .route("/v1/agents/{id}/messages", post(submit_message))
        .route("/v1/agents/{id}/cancel", post(cancel_agent_turn))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/sessions/{id}/events.json", get(session_events_json))
        .route("/v1/sessions/{id}/compact", post(compact_session))
        .route("/v1/sessions/{id}/rewind", post(rewind_session))
        .route("/v1/approvals", get(approval_stream))
        .route("/v1/approvals/pending", get(pending_approvals))
        .route("/v1/approvals/{id}/respond", post(respond_approval))
        .route("/v1/trust", post(trust_workspace))
        .route("/v1/mode", get(current_mode).post(set_mode))
        .layer(axum::middleware::from_fn(move |req, next| {
            let expected = auth_token.clone();
            async move { authorize(req, next, expected).await }
        }))
        // CORS sits OUTSIDE auth so a browser preflight (which carries
        // no Authorization header) is answered by the layer itself.
        .layer(dev_loopback_cors())
        .with_state(state);
    GatewayRouter { inner: protected }
}

/// The CORS posture: a DEV-LOOPBACK allow, not a
/// production policy. Origins `http://localhost:*` and
/// `http://127.0.0.1:*` may send GET/POST with `Authorization` and
/// `Content-Type`; everything else gets no allow headers. The server
/// binds loopback by default — when it is exposed beyond loopback, this
/// layer must be revisited, not trusted.
pub fn dev_loopback_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(
            |origin: &HeaderValue, _parts: &axum::http::request::Parts| is_loopback_origin(origin),
        ))
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            HeaderName::from_static("authorization"),
            HeaderName::from_static("content-type"),
        ])
}

/// Exact-host loopback check — the HOST must be `localhost`, `127.0.0.1`
/// or `[::1]`, any port. Prefix matching would admit lookalike hosts
/// (`127.0.0.10`, `localhost.evil.com`), which a shared dev machine must
/// not trust.
fn is_loopback_origin(origin: &HeaderValue) -> bool {
    let Some(rest) = origin.as_bytes().strip_prefix(b"http://") else {
        return false;
    };
    let host_end = rest
        .iter()
        .position(|byte| *byte == b':' || *byte == b'/')
        .unwrap_or(rest.len());
    let host = std::str::from_utf8(&rest[..host_end]).unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

async fn authorize(
    req: axum::extract::Request,
    next: axum::middleware::Next,
    expected: Option<String>,
) -> Result<axum::response::Response, StatusCode> {
    let Some(expected) = expected else {
        return Ok(next.run(req).await);
    };
    let headers = req.headers();
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token);
    match presented {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => {
            Ok(next.run(req).await)
        }
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

/// The bearer credentials from an `Authorization` header value. The
/// scheme match is ASCII case-insensitive (RFC 9110 11.2: an
/// auth-scheme is case-insensitive — `bearer`, `Bearer`, `BEARER` are
/// all the same scheme); everything after the scheme is the token.
/// Operates on bytes so a non-ASCII header cannot panic on a slice.
fn bearer_token(header: &str) -> Option<&str> {
    let bytes = header.as_bytes();
    if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"Bearer ") {
        Some(&header[7..])
    } else {
        None
    }
}

/// Constant-time byte equality for secret comparison. The length check
/// is the only data-dependent early exit, and it reveals only the
/// length class of the expected token, never its content; the body
/// folds XOR over the whole input so timing does not show where a
/// guess first diverged. Hand-rolled because the workspace carries no
/// constant-time crate and this is the one place that needs one.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0_u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[derive(Deserialize)]
struct Empty {}

async fn create_session(
    State(state): State<Arc<GatewayState>>,
    Json(_body): Json<Empty>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let session = state.create_session()?;
    Ok(Json(json!({ "session_id": session.0 })))
}

/// The durable session listing (the `--continue` fact): every session
/// with a durable log, newest durable write first, the last write in
/// epoch millis. A frontend picks `[0]` and never touches the store's
/// directory. An empty listing (`{"sessions":[]}`) is the honest answer
/// of a store with no durable sessions.
async fn list_sessions(State(state): State<Arc<GatewayState>>) -> Json<serde_json::Value> {
    let listed = state.sessions.list_recent();
    Json(json!({
        "sessions": listed
            .iter()
            .map(|(id, modified)| json!({ "id": id.0, "modified": modified.0 }))
            .collect::<Vec<_>>(),
    }))
}

async fn create_agent(
    State(state): State<Arc<GatewayState>>,
    Json(_body): Json<Empty>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let agent = state.create_agent()?;
    Ok(Json(json!({ "agent_id": agent.0 })))
}

/// Bind a NEW agent to an EXISTING durable session
/// (`POST /v1/sessions/{id}/agents`): the reopened conversation's
/// door — turns admitted through the bound agent append to THAT
/// session. `200` answers what `POST /v1/agents` answers plus the
/// session it bound to; `404` when the session is unknown to the
/// store (the session-addressed path owns that status).
async fn bind_agent_to_session(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(_body): Json<Empty>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let session = parse_session(&id)?;
    let entry = state.create_agent_for(&session)?;
    Ok(Json(
        json!({ "agent_id": entry.id.0, "session_id": entry.session.0 }),
    ))
}

async fn agent_status(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let agent = parse_agent(&id)?;
    let busy = state.agent_busy(&agent)?;
    let session = state.agent_session(&agent)?;
    Ok(Json(json!({ "busy": busy, "session_id": session.0 })))
}

#[derive(Deserialize)]
struct SubmitMessage {
    command_id: String,
    text: String,
}

async fn submit_message(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(body): Json<SubmitMessage>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let agent = parse_agent(&id)?;
    let admitted = state.submit_message(&agent, CommandId(body.command_id), body.text)?;
    // Admission acknowledged — completion lives in events.follow.
    Ok(Json(
        json!({ "admitted": admitted, "duplicate": !admitted }),
    ))
}

#[derive(Deserialize)]
struct EventCursor {
    after: Option<u64>,
}

/// The header a browser-native `EventSource` carries on reconnect: the
/// id of the last event it saw — the seq each committed frame is
/// emitted with.
const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

/// The resume cursor the client last saw, from its `Last-Event-ID`
/// header. `None` when the header is absent or not a `u64` — the
/// caller then starts from the whole log (a reconnect must not fail
/// on a corrupted cursor).
fn last_event_id(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(&LAST_EVENT_ID)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

async fn session_events(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(cursor): Query<EventCursor>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, GatewayApiError> {
    let session = parse_session(&id)?;
    let handle = state.sessions.open(&session)?;
    // Cursor precedence: an explicit `after` query param wins; without
    // one, an EventSource reconnect resumes from its `Last-Event-ID`
    // header; with neither (or an unparseable header), the whole log
    // plays.
    let after = cursor.after.or_else(|| last_event_id(&headers)).map_or(
        prax_contract::session::SessionSeq(0),
        prax_contract::session::SessionSeq,
    );
    // SUBSCRIBE FIRST: an event committed between "read the log" and
    // "attach live" would land in NEITHER — read and subscribe are two
    // calls, and the window between them is a permanent gap.
    // Subscribing before the read means that window's
    // commits sit in the live buffer; the catch-up below delivers them
    // from the durable log, and the live leg skips every seq the
    // catch-up already covered (the cursor seeds at the catch-up
    // tail). A live subscriber that overruns the broadcast buffer is
    // never left guessing: the feed surfaces a visible `events/gap`
    // frame (missed count + resume cursor) instead of silently
    // skipping committed events.
    let live = handle.subscribe();
    // Transient token deltas ride the SAME stream under their own tag:
    // `assistant/delta` lines are lossy (no seq, no replay — a client
    // joining late waits for the next fragment; the committed
    // `assistant/message` is the authoritative settle).
    let transient = handle.subscribe_transient();
    // Gap-free cut: everything committed strictly after the cursor
    // (the cursor itself is never redelivered; `after=0` means the
    // whole log), then the live feed.
    let catch_up: Vec<_> = handle
        .events(Some(after))
        .into_iter()
        .filter(|event| after.0 == 0 || event.seq.0 > after.0)
        .collect();
    // The resume cursor seeds at the catch-up tail — the last seq this
    // stream has delivered — so a lagged client re-pages from exactly
    // what it has seen. `None` when the catch-up was empty: NOTHING has
    // been delivered yet, so the live leg must deliver everything, seq
    // 0 included (a session's first event carries seq 0 — seeding 0 as
    // "delivered" would drop it as false overlap).
    let cursor = catch_up.last().map(|event| event.seq);
    let catch_up_stream = futures_util::stream::iter(
        catch_up
            .into_iter()
            .map(|event| Ok::<_, Infallible>(line_event(&event))),
    );
    let live_stream = committed_live_stream(live, cursor)
        .filter_map(|frame| futures_util::future::ready(render_committed(frame)));
    let transient_stream =
        tokio_stream::wrappers::BroadcastStream::new(transient).filter_map(|item| {
            futures_util::future::ready(item.ok().map(|delta| {
                Ok::<_, Infallible>(
                    Event::default().data(
                        serde_json::json!({
                            "event": "assistant/delta",
                            "data": delta,
                        })
                        .to_string(),
                    ),
                )
            }))
        });
    // `select`, not `chain`: the live ledger stream never ends, so a
    // chained transient leg would never run.
    let merged = futures_util::stream::select(live_stream, transient_stream);
    let stream = catch_up_stream.chain(merged);
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn line_event(event: &prax_contract::session::SessionEvent) -> Event {
    let wire_line = wire::to_line(event).unwrap_or_else(|error| {
        serde_json::json!({ "unserializable": error.to_string() }).to_string()
    });
    // The SSE id IS the committed seq: the line body carries it already,
    // and the id is what lets a browser-native EventSource reconnect
    // with Last-Event-ID later. Transient delta frames stay id-less —
    // they are lossy by design and must never anchor a cursor.
    Event::default().id(event.seq.0.to_string()).data(wire_line)
}

/// One live-feed broadcast item's frame.
#[derive(Debug, Clone, PartialEq)]
enum FeedFrame<T> {
    /// A live item, rendered the way the feed renders its items.
    Item(T),
    /// The subscriber lagged: `missed` buffered items were overwritten
    /// before it read them. `resume` is the cursor to re-page after —
    /// the durable log still holds everything the live buffer lost.
    Lagged {
        /// How many items were skipped.
        missed: u64,
        /// The seq to re-page after (`None` when the feed has none).
        resume: Option<prax_contract::session::SessionSeq>,
    },
    /// The feed closed; the stream ends.
    End,
}

/// Widen the wrapper's item error to the full receive domain. The
/// wrapper itself ends the stream on `Closed`, so only `Lagged` ever
/// arrives as an item — the widening lets the frame mappers be total
/// over the three receive shapes (item, lag, close).
fn broadcast_item_error(error: &BroadcastStreamRecvError) -> broadcast::error::RecvError {
    match error {
        BroadcastStreamRecvError::Lagged(n) => broadcast::error::RecvError::Lagged(*n),
    }
}

/// The committed live leg: every broadcast item — lags included — maps
/// to an OPTIONAL frame, `None` when the item is a duplicate the
/// catch-up already delivered. The cursor starts at the catch-up tail
/// (`None` when the catch-up was empty: nothing delivered yet) and
/// follows live commits.
fn committed_live_stream(
    live: broadcast::Receiver<prax_contract::session::SessionEvent>,
    mut cursor: Option<prax_contract::session::SessionSeq>,
) -> impl futures_util::Stream<Item = FeedFrame<prax_contract::session::SessionEvent>> {
    tokio_stream::wrappers::BroadcastStream::new(live).filter_map(move |item| {
        futures_util::future::ready(committed_frame(
            item.map_err(|error| broadcast_item_error(&error)),
            &mut cursor,
        ))
    })
}

/// Map one committed-live item (and the resume cursor it leaves) to a
/// frame: a commit carries the event and advances the cursor, a lag
/// becomes a visible gap frame keeping the cursor, a close ends, and —
/// when the cursor holds a delivered seq — a commit at or before it is
/// the subscribe/read overlap the catch-up already delivered, skipped
/// so no fact arrives twice.
fn committed_frame(
    item: Result<prax_contract::session::SessionEvent, broadcast::error::RecvError>,
    cursor: &mut Option<prax_contract::session::SessionSeq>,
) -> Option<FeedFrame<prax_contract::session::SessionEvent>> {
    match item {
        Ok(event) if cursor.is_some_and(|delivered| event.seq <= delivered) => None,
        Ok(event) => {
            *cursor = Some(event.seq);
            Some(FeedFrame::Item(event))
        }
        Err(broadcast::error::RecvError::Lagged(missed)) => Some(FeedFrame::Lagged {
            missed,
            resume: *cursor,
        }),
        Err(broadcast::error::RecvError::Closed) => Some(FeedFrame::End),
    }
}

/// The gap frame body: the tag, the missed count, the resume cursor.
fn gap_body(missed: u64, resume: Option<prax_contract::session::SessionSeq>) -> String {
    serde_json::json!({
        "event": "events/gap",
        "missed": missed,
        "resume": resume.map_or(0, |seq| seq.0),
    })
    .to_string()
}

/// Render a committed frame: the wire line with the seq as the SSE id
/// (Last-Event-ID fuel), a lag as an id-less `events/gap` body — the
/// resume cursor travels inside the body because a gap must never
/// anchor Last-Event-ID — and nothing once the feed ends.
fn render_committed(
    frame: FeedFrame<prax_contract::session::SessionEvent>,
) -> Option<Result<Event, Infallible>> {
    match frame {
        FeedFrame::Item(event) => Some(Ok(line_event(&event))),
        FeedFrame::Lagged { missed, resume } => {
            Some(Ok(Event::default().data(gap_body(missed, resume))))
        }
        FeedFrame::End => None,
    }
}

/// The committed-events PAGE (the app-core `fetchEventPage` seam):
/// the same projection the SSE catch-up replays, one JSON response
/// instead of a stream. Cursor semantics match the SSE `after` exactly —
/// `after=0` (or absent) means the whole log, otherwise strictly the
/// events AFTER the cursor; the cursor never redelivers, so paging
/// `after=<last returned seq>` is gap-free. `has_more` says whether a
/// next page exists.
#[derive(Deserialize)]
struct EventPage {
    after: Option<u64>,
    limit: Option<usize>,
}

/// Page size bounds: a default that keeps one response light, a cap so
/// a forgotten `limit` cannot turn the page route into a whole-log dump.
const DEFAULT_PAGE_LIMIT: usize = 200;
const MAX_PAGE_LIMIT: usize = 1000;

async fn session_events_json(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(page): Query<EventPage>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let session = parse_session(&id)?;
    let handle = state.sessions.open(&session)?;
    let after = page.after.map_or(
        prax_contract::session::SessionSeq(0),
        prax_contract::session::SessionSeq,
    );
    let limit = page.limit.unwrap_or(DEFAULT_PAGE_LIMIT).min(MAX_PAGE_LIMIT);
    // Same cut the SSE catch-up uses (see `session_events`).
    let events: Vec<_> = handle
        .events(Some(after))
        .into_iter()
        .filter(|event| after.0 == 0 || event.seq.0 > after.0)
        .collect();
    let has_more = events.len() > limit;
    let lines: Vec<String> = events
        .into_iter()
        .take(limit)
        .map(|event| {
            wire::to_line(&event)
                .unwrap_or_else(|error| json!({ "unserializable": error.to_string() }).to_string())
        })
        .collect();
    Ok(Json(json!({ "events": lines, "has_more": has_more })))
}

/// Compact one session now (`POST /v1/sessions/{id}/compact`): the
/// operator's manual compaction through the contract compactor seam —
/// the same `CompactorSlot` the agent loop's turn boundary resolves.
/// `200` carries the compaction id (the marker event — the log is never
/// rewritten); `400` names the refusal (no compactor wired, nothing to
/// compact, an unsafe boundary, a failed summary); the store's own
/// statuses follow the shared error map (404 unknown, 503 refused).
async fn compact_session(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let session = parse_session(&id)?;
    let compaction = state.compact_session(&session).await?;
    Ok(Json(json!({ "compaction": compaction.0 })))
}

/// Undo the session's most recent rewritable file mutation
/// (`POST /v1/sessions/{id}/rewind`): the `builtin/rewind` tool's exact
/// invoke path — list, pick the latest, restore — with the owning agent
/// resolved through the registry so the restore's effect ledger names
/// the real caller. `200` carries the tool's note; `400` the refusal
/// (no tools wired, nothing rewritable, the restore itself failed);
/// `404` when no agent owns the session.
async fn rewind_session(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let session = parse_session(&id)?;
    let note = state.rewind_latest(&session)?;
    Ok(Json(json!({ "note": note })))
}

/// Map one approval-feed item to a frame: a notice, a lag gap, or the
/// end. The feed has no cursor — the reliable resume is the snapshot
/// route — so `resume` is `None`.
fn approval_frame(
    item: Result<ApprovalNotice, broadcast::error::RecvError>,
) -> FeedFrame<ApprovalNotice> {
    match item {
        Ok(notice) => FeedFrame::Item(notice),
        Err(broadcast::error::RecvError::Lagged(missed)) => FeedFrame::Lagged {
            missed,
            resume: None,
        },
        Err(broadcast::error::RecvError::Closed) => FeedFrame::End,
    }
}

/// The approval gap body: the missed count and the snapshot route that
/// never misses an ask.
fn approval_gap_body(missed: u64) -> String {
    serde_json::json!({
        "missed": missed,
        "resume": "GET /v1/approvals/pending",
    })
    .to_string()
}

/// Render an approval frame: the notice under the `approval` tag (a
/// notice that fails to serialize is dropped, as before), a lag under
/// `approval/gap` pointing at the snapshot route, nothing at the end.
fn render_approval(frame: FeedFrame<ApprovalNotice>) -> Option<Result<Event, Infallible>> {
    match frame {
        FeedFrame::Item(notice) => serde_json::to_string(&notice)
            .ok()
            .map(|data| Ok::<_, Infallible>(Event::default().event("approval").data(data))),
        FeedFrame::Lagged { missed, .. } => Some(Ok(Event::default()
            .event("approval/gap")
            .data(approval_gap_body(missed)))),
        FeedFrame::End => None,
    }
}

async fn approval_stream(
    State(state): State<Arc<GatewayState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let feed = state.approval_feed();
    let stream = tokio_stream::wrappers::BroadcastStream::new(feed)
        .map(|item| approval_frame(item.map_err(|error| broadcast_item_error(&error))))
        .filter_map(|frame| futures_util::future::ready(render_approval(frame)));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct RespondBody {
    decision: ApprovalAnswer,
}

/// Interrupt the agent's in-flight turn (CC-F-08 server side, CC-B-13):
/// the drive loop settles the turn itself with
/// `turn/end{reason:interrupted}`; an approval the turn was blocked on
/// is rejected through the approval service's normal deny path.
/// `cancelled:false` means no turn was running (or the cancel landed in
/// the admission-to-first-step registration window — retry).
async fn cancel_agent_turn(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let agent = parse_agent(&id)?;
    let cancelled = state.cancel_turn(&agent)?;
    Ok(Json(json!({ "cancelled": cancelled })))
}

/// The reliable approvals contract: a snapshot of what currently waits
/// for a human. Polling this never misses an ask (the SSE feed is
/// best-effort live push on top of the same state; when that feed
/// overruns its buffer it says so with an `approval/gap` frame that
/// points back here).
///
/// FE-A5 note: each notice carries `approval`, `summary`, `expires_at`,
/// the `operation_hash` the decision binds to, and the asker's `scope`
/// and `risk` disclosure. A decision token still has NO server source —
/// see `ApprovalNotice` in `state.rs` and the parity doc's FE-A5 note;
/// do not fabricate it client-side.
async fn pending_approvals(State(state): State<Arc<GatewayState>>) -> Json<serde_json::Value> {
    Json(json!({ "pending": state.pending_approvals() }))
}

async fn respond_approval(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(body): Json<RespondBody>,
) -> Json<serde_json::Value> {
    let delivered = state.respond(&id, body.decision);
    Json(json!({ "delivered": delivered }))
}

#[derive(Deserialize)]
struct SetModeBody {
    mode: String,
}

/// Switch the permission mode at runtime (`{"mode": "plan"}`). `200`
/// acknowledges the switch; `400` carries the honest refusal — no mode
/// switch wired into this gateway, or an unknown mode name.
async fn set_mode(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<SetModeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.set_mode(&body.mode) {
        Ok(()) => Ok(Json(json!({ "mode": body.mode }))),
        Err(reason) => Err((StatusCode::BAD_REQUEST, Json(json!({ "error": reason })))),
    }
}

/// The live posture (`GET /v1/mode`) — the status-line facts a frontend
/// renders honestly: the tracked mode name, the trust fact (the
/// untrusted posture included), and the resolved model route. `400`
/// when no posture read is wired into this gateway: it cannot report a
/// posture it cannot read.
async fn current_mode(
    State(state): State<Arc<GatewayState>>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let status = state.mode_status()?;
    Ok(Json(json!({
        "mode": status.mode,
        "trusted": status.trusted,
        "model": status.model,
    })))
}

/// Trust the workspace (`POST /v1/trust`): the boot's trust lift — the
/// wired seam persists the operator-level trust record FIRST (a failed
/// write refuses and the session stays restricted) and lifts the live
/// policy through the boot's composition. `200` carries the posture
/// name the policy now carries; `400` the honest refusal (no lift
/// wired, or the record write failed).
async fn trust_workspace(
    State(state): State<Arc<GatewayState>>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let posture = state.trust()?;
    Ok(Json(json!({ "trusted": true, "posture": posture })))
}

fn parse_agent(id: &str) -> Result<AgentId, GatewayApiError> {
    uuid::Uuid::parse_str(id)
        .map(AgentId)
        .map_err(|_| GatewayApiError::from(GatewayError::UnknownAgent))
}

fn parse_session(id: &str) -> Result<SessionId, GatewayApiError> {
    uuid::Uuid::parse_str(id)
        .map(SessionId)
        .map_err(|_| GatewayApiError::from(GatewayError::UnknownAgent))
}

/// Errors as the wire sees them.
pub struct GatewayApiError(GatewayError);

impl From<SessionError> for GatewayApiError {
    fn from(error: SessionError) -> Self {
        GatewayError::Session(error).into()
    }
}

impl From<GatewayError> for GatewayApiError {
    fn from(error: GatewayError) -> Self {
        Self(error)
    }
}

impl axum::response::IntoResponse for GatewayApiError {
    fn into_response(self) -> axum::response::Response {
        let status = match &self.0 {
            // Both "unknown" shapes are the client's missing resource.
            GatewayError::UnknownAgent | GatewayError::Session(SessionError::UnknownSession) => {
                StatusCode::NOT_FOUND
            }
            // A store refusal is not the client's missing resource and
            // not (necessarily) a bug: name it as the store failing.
            GatewayError::Session(_) => StatusCode::SERVICE_UNAVAILABLE,
            // A live operation this gateway cannot fulfill (a seam not
            // wired, or the operation itself refused): the client asked
            // well but the answer is no — 400 with the honest reason.
            GatewayError::Refused(_) => StatusCode::BAD_REQUEST,
        };
        (status, Json(json!({ "error": self.0.to_string() }))).into_response()
    }
}

impl std::fmt::Debug for GatewayApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GatewayApiError({:?})", self.0)
    }
}

impl std::fmt::Display for GatewayApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for GatewayApiError {}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use prax_contract::approval::Risk;
    use prax_contract::session::{SessionEventData, TurnId};

    fn turn_start(turn: u64) -> prax_contract::session::SessionEvent {
        prax_contract::session::SessionEvent {
            seq: prax_contract::session::SessionSeq(turn),
            time: prax_contract::session::Timestamp(0),
            data: SessionEventData::TurnStart { turn: TurnId(turn) },
        }
    }

    /// All receive shapes map honestly on the committed feed: a commit
    /// carries the event and advances the cursor, a lag becomes a
    /// visible gap keeping the cursor, a close ends the stream — and a
    /// commit at or before the cursor is the subscribe/read overlap the
    /// catch-up already delivered, so it maps to NOTHING (no fact
    /// arrives twice on one stream).
    #[test]
    fn committed_frame_maps_the_receive_shapes_and_skips_catch_up_overlap() {
        let mut cursor = Some(prax_contract::session::SessionSeq(41));

        assert_eq!(
            committed_frame(Ok(turn_start(41)), &mut cursor),
            None,
            "a seq the catch-up already delivered is skipped, not redelivered"
        );
        assert_eq!(
            cursor,
            Some(prax_contract::session::SessionSeq(41)),
            "a skipped overlap never moves the cursor"
        );

        assert_eq!(
            committed_frame(Ok(turn_start(42)), &mut cursor),
            Some(FeedFrame::Item(turn_start(42))),
            "a fresh commit carries the event itself"
        );
        assert_eq!(
            cursor,
            Some(prax_contract::session::SessionSeq(42)),
            "delivery advances the resume cursor"
        );

        assert_eq!(
            committed_frame(Err(broadcast::error::RecvError::Lagged(3)), &mut cursor),
            Some(FeedFrame::Lagged {
                missed: 3,
                resume: Some(prax_contract::session::SessionSeq(42)),
            }),
            "a lag is a visible gap carrying missed count + resume cursor"
        );
        assert_eq!(
            cursor,
            Some(prax_contract::session::SessionSeq(42)),
            "a lag never advances the resume cursor"
        );

        assert_eq!(
            committed_frame(Err(broadcast::error::RecvError::Closed), &mut cursor),
            Some(FeedFrame::End),
            "a closed feed ends the stream"
        );
    }

    /// An empty catch-up means NOTHING has been delivered yet: the very
    /// first committed event (seq 0) must reach the live leg, and the
    /// lag's resume cursor stays "the whole log" until something is
    /// delivered. Seeding the cursor at 0 instead would drop the first
    /// event as false overlap.
    #[test]
    fn an_empty_catch_up_delivers_seq_zero() {
        let mut cursor = None;

        assert_eq!(
            committed_frame(Ok(turn_start(0)), &mut cursor),
            Some(FeedFrame::Item(turn_start(0))),
            "seq 0 on a stream that delivered nothing yet is a fresh fact"
        );
        assert_eq!(
            cursor,
            Some(prax_contract::session::SessionSeq(0)),
            "delivery advances the cursor even from nothing"
        );
        assert_eq!(
            committed_frame(Ok(turn_start(0)), &mut cursor),
            None,
            "a replayed seq 0 after delivery IS overlap and is skipped"
        );

        let mut cursor = None;
        assert_eq!(
            committed_frame(Err(broadcast::error::RecvError::Lagged(2)), &mut cursor),
            Some(FeedFrame::Lagged {
                missed: 2,
                resume: None,
            }),
            "with nothing delivered, the safe resume is the whole log"
        );
    }

    /// The auth scheme is case-insensitive (RFC 9110 11.2) and the
    /// byte-level parse cannot panic on a non-ASCII header.
    #[test]
    fn bearer_scheme_matches_case_insensitively_and_never_panics() {
        assert_eq!(bearer_token("Bearer s3cret"), Some("s3cret"));
        assert_eq!(bearer_token("bearer s3cret"), Some("s3cret"));
        assert_eq!(bearer_token("BEARER s3cret"), Some("s3cret"));
        assert_eq!(bearer_token("BeArEr s3cret"), Some("s3cret"));
        assert_eq!(
            bearer_token("Bearer  spaced"),
            Some(" spaced"),
            "everything after the scheme is the token, as before"
        );
        assert_eq!(
            bearer_token("Bearer"),
            None,
            "a scheme with no SP is no bearer pair"
        );
        assert_eq!(
            bearer_token("Bearerx s3cret"),
            None,
            "the scheme is exactly bearer+SP"
        );
        assert_eq!(bearer_token("Basic s3cret"), None);
        assert_eq!(bearer_token(""), None);
        // A multibyte header must not panic on a byte-offset slice.
        assert_eq!(bearer_token("Béarer s3cret"), None);
        assert_eq!(bearer_token("Beareré"), None);
    }

    /// Constant-time equality: correct on equal, differing, and
    /// length-mismatched inputs (the timing property itself is not
    /// directly assertable — see the function docs).
    #[test]
    fn constant_time_eq_is_correct() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"s3cret", b"s3cret"));
        assert!(!constant_time_eq(b"s3cret", b"s3creT"), "content differs");
        assert!(!constant_time_eq(b"s3cret", b"s3cretX"), "length differs");
        assert!(!constant_time_eq(b"", b"x"));
    }

    /// Rendering drops nothing but the feed's own end: committed items
    /// and gaps render, the end does not.
    #[test]
    fn committed_render_yields_items_and_gaps_but_not_the_end() {
        assert!(
            render_committed(FeedFrame::Item(turn_start(1))).is_some(),
            "committed events always render"
        );
        assert!(
            render_committed(FeedFrame::Lagged {
                missed: 1,
                resume: None
            })
            .is_some(),
            "a gap renders — never silence"
        );
        assert!(
            render_committed(FeedFrame::End).is_none(),
            "the feed's end renders nothing"
        );
    }

    /// The gap frame body carries the tag, the missed count, and the
    /// resume cursor; the rendered frame itself never carries an SSE id
    /// (a gap must not anchor Last-Event-ID — the resume cursor travels
    /// in the body).
    #[test]
    fn the_gap_frame_carries_missed_and_resume_without_an_id() {
        assert_eq!(
            gap_body(3, Some(prax_contract::session::SessionSeq(41))),
            r#"{"event":"events/gap","missed":3,"resume":41}"#,
            "the body names the gap, the loss, and where to resume"
        );
        assert_eq!(
            gap_body(1, None),
            r#"{"event":"events/gap","missed":1,"resume":0}"#,
            "without a cursor the safe resume is the whole log"
        );

        let rendered = render_committed(FeedFrame::Lagged {
            missed: 3,
            resume: Some(prax_contract::session::SessionSeq(41)),
        })
        .expect("a lag renders a visible frame")
        .expect("frame errors are infallible");
        let wire = format!("{rendered:?}");
        assert!(
            !wire.contains("id:"),
            "a gap never anchors Last-Event-ID: {wire}"
        );
    }

    /// A lagged subscriber sees a gap event, not silence: with a
    /// two-slot buffer and five unread sends, the stream surfaces the
    /// three lost events as a gap frame before the retained tail, then
    /// ends cleanly when the sender closes.
    #[tokio::test]
    async fn lagged_subscriber_sees_a_gap_event_not_silence() {
        let (tx, rx) = broadcast::channel::<prax_contract::session::SessionEvent>(2);
        for turn in 1..=5 {
            tx.send(turn_start(turn))
                .expect("send into an open channel");
        }
        drop(tx);

        let frames = tokio::time::timeout(
            Duration::from_secs(2),
            committed_live_stream(rx, Some(prax_contract::session::SessionSeq(0)))
                .collect::<Vec<_>>(),
        )
        .await
        .expect("the stream ends once the sender closes");

        assert_eq!(
            frames,
            vec![
                FeedFrame::Lagged {
                    missed: 3,
                    resume: Some(prax_contract::session::SessionSeq(0)),
                },
                FeedFrame::Item(turn_start(4)),
                FeedFrame::Item(turn_start(5)),
            ],
            "the lag surfaces as a gap frame (missed + resume), not silence"
        );
    }

    /// The approval feed maps its three receive shapes; its gap has no
    /// cursor — the reliable resume is the snapshot route.
    #[test]
    fn approval_frame_maps_the_three_receive_shapes() {
        let notice = ApprovalNotice {
            approval: "ask-1".to_owned(),
            summary: "run echo".to_owned(),
            expires_at: 1,
            operation_hash: "0123456789abcdef".to_owned(),
            scope: "echo".to_owned(),
            risk: Risk::Low,
        };

        assert_eq!(
            approval_frame(Ok(notice.clone())),
            FeedFrame::Item(notice),
            "a notice carries itself"
        );
        assert_eq!(
            approval_frame(Err(broadcast::error::RecvError::Lagged(2))),
            FeedFrame::Lagged {
                missed: 2,
                resume: None
            },
            "an approval lag has no cursor to resume from"
        );
        assert_eq!(
            approval_frame(Err(broadcast::error::RecvError::Closed)),
            FeedFrame::End,
            "a closed feed ends the stream"
        );
    }

    /// An approval gap names the loss and the reliable recovery route,
    /// under its own tag; the feed's end renders nothing.
    #[test]
    fn the_approval_gap_points_at_the_snapshot_route() {
        assert_eq!(
            approval_gap_body(7),
            r#"{"missed":7,"resume":"GET /v1/approvals/pending"}"#,
            "the gap carries the missed count and the snapshot resume"
        );

        let rendered = render_approval(FeedFrame::Lagged {
            missed: 7,
            resume: None,
        })
        .expect("a lag renders a visible frame")
        .expect("frame errors are infallible");
        let wire = format!("{rendered:?}");
        assert!(
            wire.contains("approval/gap"),
            "the gap is visible under its own tag: {wire}"
        );
        assert!(
            render_approval(FeedFrame::End).is_none(),
            "the feed's end renders nothing"
        );
    }

    /// The wire mapping is honest: an unknown agent (or an unknown
    /// session) is the client's missing resource — 404; a store
    /// refusal is the server's — 503. One must never be dressed up as
    /// the other (round 4: a store failure used to read as 404
    /// "unknown agent").
    #[test]
    fn gateway_errors_map_to_honest_statuses() {
        use axum::response::IntoResponse as _;
        let status_of = |error: GatewayError| GatewayApiError::from(error).into_response().status();
        assert_eq!(
            status_of(GatewayError::UnknownAgent),
            StatusCode::NOT_FOUND,
            "an unknown agent is the client's missing resource"
        );
        assert_eq!(
            status_of(GatewayError::Session(SessionError::UnknownSession)),
            StatusCode::NOT_FOUND,
            "an unknown session is the client's missing resource"
        );
        assert_eq!(
            status_of(GatewayError::Session(SessionError::Persistence {
                detail: "disk refused".to_owned(),
            })),
            StatusCode::SERVICE_UNAVAILABLE,
            "a store refusal is the server's, not a missing resource"
        );
    }

    /// The `Last-Event-ID` header parses as the resume cursor: a valid
    /// seq is carried (whitespace tolerated), an absent header or a
    /// corrupted value falls back to nothing — the whole log — rather
    /// than failing the reconnect.
    #[test]
    fn last_event_id_parses_u64_and_defaults_to_nothing() {
        let header = |value: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(
                    &LAST_EVENT_ID,
                    HeaderValue::from_str(value).expect("header"),
                );
            }
            last_event_id(&headers)
        };
        assert_eq!(header(Some("41")), Some(41), "a valid seq is the cursor");
        assert_eq!(
            header(Some(" 41 ")),
            Some(41),
            "surrounding whitespace is tolerated"
        );
        assert_eq!(header(Some("0")), Some(0), "seq 0 is a real cursor");
        assert_eq!(header(None), None, "no header, no cursor");
        assert_eq!(
            header(Some("not-a-number")),
            None,
            "a corrupted cursor is the whole log, not a failure"
        );
        assert_eq!(
            header(Some("-1")),
            None,
            "a negative seq is not a u64 cursor"
        );
    }
}
