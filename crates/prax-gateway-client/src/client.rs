//! The typed HTTP surface of the frontend gateway.

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use prax_contract::approval::Risk;
use prax_contract::session::SessionEvent;
use prax_contract::wire;

use crate::error::GatewayError;
use crate::error::decode_error;
use crate::sse::SessionEventStream;

/// Whether an agent is mid-turn, and which session it drives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentStatus {
    /// True while the agent's session has an open turn.
    pub busy: bool,
    /// The session the agent drives (for [`GatewayClient::subscribe`]).
    pub session_id: String,
}

/// Receipt of an idempotent message admission. `duplicate: true` means
/// this exact `command_id` was already admitted and the original
/// admission stands.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MessageReceipt {
    /// Whether this call admitted the message.
    pub admitted: bool,
    /// Whether an identical command id was already admitted.
    pub duplicate: bool,
}

/// One page of committed events, the same projection the SSE catch-up
/// replays. Paging `after = <last returned seq>` is gap-free: the
/// cursor never redelivers.
#[derive(Debug, Clone, PartialEq)]
pub struct EventPage {
    /// The events strictly after the requested cursor, wire order.
    pub events: Vec<SessionEvent>,
    /// Whether a next page exists.
    pub has_more: bool,
}

/// One pending approval as the gateway advertises it. A decision binds
/// to `operation_hash`; `expires_at` (epoch millis) bounds answerability.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PendingApproval {
    /// The bridge id to answer [`GatewayClient::respond_approval`] with.
    pub approval: String,
    /// What wants to run.
    pub summary: String,
    /// Epoch millis when it stops being answerable.
    pub expires_at: u64,
    /// Digest of the exact operation the decision binds to.
    pub operation_hash: String,
    /// What the call touches, as the asking tool disclosed it.
    pub scope: String,
    /// The asking tool's own risk tier.
    pub risk: Risk,
}

/// A human's answer to a pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
pub enum ApprovalDecision {
    /// Permit once.
    Allow,
    /// Reject.
    Reject,
}

/// The most recently modified sessions, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionSummary {
    /// The session id (a UUID, as the gateway mints them).
    pub id: String,
    /// Last modification, epoch millis.
    pub modified: u64,
}

/// The current permission posture of the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ModeState {
    /// The active permission mode name.
    pub mode: String,
    /// Whether the gateway trusts its workspace.
    pub trusted: bool,
    /// The model the gateway drives.
    pub model: String,
}

#[derive(Deserialize)]
struct SessionIdBody {
    session_id: String,
}

#[derive(Deserialize)]
struct AgentIdBody {
    agent_id: String,
}

#[derive(Deserialize)]
struct CancelledBody {
    cancelled: bool,
}

#[derive(Deserialize)]
struct DeliveredBody {
    delivered: bool,
}

#[derive(Deserialize)]
struct PendingBody {
    pending: Vec<PendingApproval>,
}

#[derive(Deserialize)]
struct EventPageBody {
    events: Vec<String>,
    has_more: bool,
}

#[derive(Deserialize)]
struct ModeEchoBody {
    // The read happens in deserialization itself: the `mode` key must be
    // present and a string for the 200 to count as an acknowledgement.
    #[expect(dead_code, reason = "serde's read is invisible to the lint")]
    mode: String,
}

#[derive(Deserialize)]
struct CompactionBody {
    compaction: String,
}

#[derive(Deserialize)]
struct NoteBody {
    note: String,
}

/// The typed client for the prax frontend gateway: the only path a
/// frontend may take to the agent (HTTP for calls, SSE for the event
/// stream).
///
/// Build one per process — it holds a pooled connection client — and
/// share it freely ([`GatewayClient`] is [`Clone`] and [`Send`]).
#[derive(Debug, Clone)]
pub struct GatewayClient {
    /// The gateway's root URL, without a trailing slash.
    base: String,
    /// The bearer token, when the gateway wants auth.
    token: Option<String>,
    /// The pooled HTTP client doing the actual work.
    http: reqwest::Client,
}

impl GatewayClient {
    /// Build a client for the gateway at `base_url`
    /// (e.g. `http://127.0.0.1:8080`), presenting `token` as the bearer
    /// credential on every request when set.
    ///
    /// # Panics
    ///
    /// Panics if the HTTP client cannot initialize (TLS backend
    /// failure) — a process-level misconfiguration, not a per-call
    /// condition.
    #[must_use]
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        Self {
            base: base_url.into().trim_end_matches('/').to_owned(),
            token,
            http: reqwest::Client::new(),
        }
    }

    /// Build a client for the common loopback case
    /// `http://127.0.0.1:<port>`.
    ///
    /// # Panics
    ///
    /// As [`GatewayClient::new`].
    #[must_use]
    pub fn at_loopback(port: u16, token: Option<String>) -> Self {
        Self::new(format!("http://127.0.0.1:{port}"), token)
    }

    /// One request builder with the bearer header applied when a token
    /// is set.
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut builder = self.http.request(method, format!("{}{path}", self.base));
        if let Some(token) = &self.token {
            builder = builder.bearer_auth(token);
        }
        builder
    }

    /// Send one JSON request; a non-2xx becomes [`GatewayError::Api`]
    /// carrying the status and the raw body, a 2xx decodes into `T`.
    ///
    /// # Errors
    ///
    /// Transport failure, a non-2xx status, or a 2xx body that is not
    /// the expected JSON shape.
    async fn send_json<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<T, GatewayError> {
        let response = builder.send().await.map_err(GatewayError::from)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(GatewayError::Api {
                status: status.as_u16(),
                body,
            });
        }
        response.json::<T>().await.map_err(decode_error)
    }

    /// Create a session; returns the gateway-minted session id.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn create_session(&self) -> Result<String, GatewayError> {
        let body: SessionIdBody = self
            .send_json(
                self.request(reqwest::Method::POST, "/v1/sessions")
                    .json(&json!({})),
            )
            .await?;
        Ok(body.session_id)
    }

    /// Create an agent (with its session); returns the agent id.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn create_agent(&self) -> Result<String, GatewayError> {
        let body: AgentIdBody = self
            .send_json(
                self.request(reqwest::Method::POST, "/v1/agents")
                    .json(&json!({})),
            )
            .await?;
        Ok(body.agent_id)
    }

    /// Bind a NEW agent to an EXISTING durable session (the reopen
    /// path's door: `POST /v1/sessions/{id}/agents`); returns the
    /// agent id — turns admitted through it append to THAT session. An
    /// unknown session is [`GatewayError::Api`] with the gateway's 404.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn create_agent_for(&self, session: &str) -> Result<String, GatewayError> {
        let body: AgentIdBody = self
            .send_json(
                self.request(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{session}/agents"),
                )
                .json(&json!({})),
            )
            .await?;
        Ok(body.agent_id)
    }

    /// Whether the agent is mid-turn, and which session it drives.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn agent_status(&self, agent: &str) -> Result<AgentStatus, GatewayError> {
        self.send_json(self.request(reqwest::Method::GET, &format!("/v1/agents/{agent}/status")))
            .await
    }

    /// Submit a user message to the agent idempotently (`command_id`
    /// deduplicates replays); completion lives on the event stream, not
    /// in this reply.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn submit_message(
        &self,
        agent: &str,
        command_id: &str,
        text: &str,
    ) -> Result<MessageReceipt, GatewayError> {
        self.send_json(
            self.request(
                reqwest::Method::POST,
                &format!("/v1/agents/{agent}/messages"),
            )
            .json(&json!({ "command_id": command_id, "text": text })),
        )
        .await
    }

    /// Cancel the agent's in-flight turn; `false` means no turn was
    /// running (retry once if the cancel raced the admission).
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn cancel_turn(&self, agent: &str) -> Result<bool, GatewayError> {
        let body: CancelledBody = self
            .send_json(
                self.request(reqwest::Method::POST, &format!("/v1/agents/{agent}/cancel"))
                    .json(&json!({})),
            )
            .await?;
        Ok(body.cancelled)
    }

    /// One page of committed events as JSON — the SSE catch-up's
    /// projection, for polling and cold starts. `after` is the last seq
    /// seen (`None` or 0 = the whole log), `limit` bounds the page.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`]; a line that is not a valid
    /// wire envelope is [`GatewayError::Wire`].
    pub async fn session_events_json(
        &self,
        session: &str,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Result<EventPage, GatewayError> {
        let mut query = Vec::new();
        if let Some(after) = after {
            query.push(format!("after={after}"));
        }
        if let Some(limit) = limit {
            query.push(format!("limit={limit}"));
        }
        let path = if query.is_empty() {
            format!("/v1/sessions/{session}/events.json")
        } else {
            format!("/v1/sessions/{session}/events.json?{}", query.join("&"))
        };
        let body: EventPageBody = self
            .send_json(self.request(reqwest::Method::GET, &path))
            .await?;
        let mut events = Vec::with_capacity(body.events.len());
        for line in body.events {
            let event = wire::from_line(&line)
                .map_err(|error| GatewayError::Wire(format!("event page line: {error}")))?;
            events.push(event);
        }
        Ok(EventPage {
            events,
            has_more: body.has_more,
        })
    }

    /// The approvals snapshot: everything currently waiting for a
    /// human. This — not the best-effort live feed — is the reliable
    /// contract; poll it to never miss an ask.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn pending_approvals(&self) -> Result<Vec<PendingApproval>, GatewayError> {
        let body: PendingBody = self
            .send_json(self.request(reqwest::Method::GET, "/v1/approvals/pending"))
            .await?;
        Ok(body.pending)
    }

    /// Answer a pending approval; the returned `bool` says the answer
    /// was delivered (unknown ids and double answers are no-ops that
    /// read `false`).
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn respond_approval(
        &self,
        approval: &str,
        decision: ApprovalDecision,
    ) -> Result<bool, GatewayError> {
        let body: DeliveredBody = self
            .send_json(
                self.request(
                    reqwest::Method::POST,
                    &format!("/v1/approvals/{approval}/respond"),
                )
                .json(&json!({ "decision": decision })),
            )
            .await?;
        Ok(body.delivered)
    }

    /// Switch the permission mode at runtime. A 400 (no switch wired,
    /// or an unknown mode) is [`GatewayError::Api`] carrying the
    /// gateway's reason.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn set_mode(&self, mode: &str) -> Result<(), GatewayError> {
        let _body: ModeEchoBody = self
            .send_json(
                self.request(reqwest::Method::POST, "/v1/mode")
                    .json(&json!({ "mode": mode })),
            )
            .await?;
        Ok(())
    }

    /// Subscribe to the session's event stream (SSE). `after` seeds the
    /// catch-up cursor (`None` = the whole log); the stream then runs
    /// live until the gateway closes it. Reconnects go through
    /// [`GatewayClient::resume`].
    ///
    /// # Errors
    ///
    /// The initial request failed or was refused (a non-2xx).
    pub async fn subscribe(
        &self,
        session: &str,
        after: Option<u64>,
    ) -> Result<SessionEventStream, GatewayError> {
        let path = match after {
            Some(cursor) => format!("/v1/sessions/{session}/events?after={cursor}"),
            None => format!("/v1/sessions/{session}/events"),
        };
        let response = self
            .request(reqwest::Method::GET, &path)
            .send()
            .await
            .map_err(GatewayError::from)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(GatewayError::Api {
                status: status.as_u16(),
                body,
            });
        }
        Ok(SessionEventStream::new(session.to_owned(), response))
    }

    /// The reconnect helper: re-subscribe to `previous`'s session from
    /// the last committed seq it delivered, so the catch-up replays
    /// exactly the events missed while disconnected.
    ///
    /// # Errors
    ///
    /// As [`GatewayClient::subscribe`].
    pub async fn resume(
        &self,
        previous: &SessionEventStream,
    ) -> Result<SessionEventStream, GatewayError> {
        self.subscribe(previous.session(), previous.cursor()).await
    }

    /// Ask the gateway to compact `session`'s history; returns the
    /// compaction id. A refusal (unknown session, compaction failed)
    /// arrives as [`GatewayError::Api`] with the gateway's reason text.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    // route added by the gateway work
    pub async fn compact(&self, session: &str) -> Result<String, GatewayError> {
        let body: CompactionBody = self
            .send_json(
                self.request(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{session}/compact"),
                )
                .json(&json!({})),
            )
            .await?;
        Ok(body.compaction)
    }

    /// Trust the workspace the gateway runs in; returns the lifted
    /// posture (the gateway always reports `trusted: true` on success —
    /// a refused lift is an error, never a false `trusted`).
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn trust_workspace(&self) -> Result<String, GatewayError> {
        // The gateway reports `trusted: true` here or answers with an
        // error — a refused lift never yields a false `trusted`.
        #[derive(serde::Deserialize)]
        struct TrustBody {
            posture: String,
        }
        let body: TrustBody = self
            .send_json(
                self.request(reqwest::Method::POST, "/v1/trust")
                    .json(&json!({})),
            )
            .await?;
        Ok(body.posture)
    }

    /// Rewind `session`'s last rewindable file operation; returns the
    /// gateway's note.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    // route added by the gateway work
    pub async fn rewind(&self, session: &str) -> Result<String, GatewayError> {
        let body: NoteBody = self
            .send_json(
                self.request(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{session}/rewind"),
                )
                .json(&json!({})),
            )
            .await?;
        Ok(body.note)
    }

    /// The current permission posture: mode, workspace trust, model.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    // route added by the gateway work
    pub async fn get_mode(&self) -> Result<ModeState, GatewayError> {
        self.send_json(self.request(reqwest::Method::GET, "/v1/mode"))
            .await
    }

    /// The most recently modified sessions, newest first.
    ///
    /// # Errors
    ///
    /// See [`GatewayClient::send_json`].
    pub async fn recent_sessions(&self) -> Result<Vec<SessionSummary>, GatewayError> {
        #[derive(serde::Deserialize)]
        struct SessionsBody {
            sessions: Vec<SessionSummary>,
        }
        let body: SessionsBody = self
            .send_json(self.request(reqwest::Method::GET, "/v1/sessions"))
            .await?;
        Ok(body.sessions)
    }
}
