//! The HTTP surface: routes, auth, SSE streams.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};

use prax_contract::auth::CommandId;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::wire;

use crate::state::{ApprovalAnswer, GatewayError, GatewayState};
use prax_sessions::core::SessionError;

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
        .route("/v1/sessions", post(create_session))
        .route("/v1/agents", post(create_agent))
        .route("/v1/agents/{id}/status", get(agent_status))
        .route("/v1/agents/{id}/messages", post(submit_message))
        .route("/v1/agents/{id}/cancel", post(cancel_agent_turn))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/sessions/{id}/events.json", get(session_events_json))
        .route("/v1/approvals", get(approval_stream))
        .route("/v1/approvals/pending", get(pending_approvals))
        .route("/v1/approvals/{id}/respond", post(respond_approval))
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

/// The CORS posture (FE-A3 enabler): a DEV-LOOPBACK allow, not a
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
        .and_then(|value| value.strip_prefix("Bearer "));
    match presented {
        Some(token) if token == expected => Ok(next.run(req).await),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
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

async fn create_agent(
    State(state): State<Arc<GatewayState>>,
    Json(_body): Json<Empty>,
) -> Result<Json<serde_json::Value>, GatewayApiError> {
    let agent = state.create_agent()?;
    Ok(Json(json!({ "agent_id": agent.0 })))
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

async fn session_events(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(cursor): Query<EventCursor>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, GatewayApiError> {
    let session = parse_session(&id)?;
    let handle = state.sessions.open(&session)?;
    let after = cursor.after.map_or(
        prax_contract::session::SessionSeq(0),
        prax_contract::session::SessionSeq,
    );
    // Gap-free cut: everything committed strictly after the cursor
    // first (the cursor itself is never redelivered; `after=0` means
    // the whole log), then the live feed. The catch-up/live seam may
    // still overlap — consumers dedup by seq.
    let catch_up: Vec<_> = handle
        .events(Some(after))
        .into_iter()
        .filter(|event| after.0 == 0 || event.seq.0 > after.0)
        .collect();
    let live = handle.subscribe();
    let catch_up_stream = futures_util::stream::iter(
        catch_up
            .into_iter()
            .map(|event| Ok::<_, Infallible>(line_event(&event))),
    );
    let live_stream = tokio_stream::wrappers::BroadcastStream::new(live).filter_map(|item| {
        futures_util::future::ready(
            item.ok()
                .map(|event| Ok::<_, Infallible>(line_event(&event))),
        )
    });
    // Transient token deltas ride the SAME stream under their own tag:
    // `assistant/delta` lines are lossy (no seq, no replay — a client
    // joining late waits for the next fragment; the committed
    // `assistant/message` is the authoritative settle).
    let transient = handle.subscribe_transient();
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

/// The committed-events PAGE (the app-core `fetchEventPage` seam, FE-A3):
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

async fn approval_stream(
    State(state): State<Arc<GatewayState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let feed = state.approval_feed();
    let stream = tokio_stream::wrappers::BroadcastStream::new(feed).filter_map(|item| {
        futures_util::future::ready(item.ok().and_then(|notice| {
            serde_json::to_string(&notice)
                .ok()
                .map(|data| Ok::<_, Infallible>(Event::default().event("approval").data(data)))
        }))
    });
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
/// best-effort live push on top of the same state).
///
/// FE-A5 note: each notice carries `approval`, `summary`, `expires_at`
/// and the `operation_hash` the decision binds to. `scope`, risk tier
/// and a decision token have NO server source yet — see
/// `ApprovalNotice` in `state.rs` and the parity doc's FE-A5 note; do
/// not fabricate them client-side.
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
            GatewayError::UnknownAgent | GatewayError::Session(_) => StatusCode::NOT_FOUND,
            GatewayError::ApprovalTimeout => StatusCode::CONFLICT,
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
