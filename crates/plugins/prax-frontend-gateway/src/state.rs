//! Gateway state: shared services, the human-approval bridge, notices.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Decision as ApprovalDecision, Risk};
use prax_contract::auth::{CommandId, PrincipalId};
use prax_contract::session::{Admission, AdmittedCommand, AgentRegistry, Compactor, RegistryError};
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{DerivedSurface, SessionEventData, SurfaceOp};
use prax_contract::session::{SessionError, SessionStore, now_millis};
use prax_contract::turn::{TurnDriver, TurnError};

/// How long a human may answer before the bridge denies. Declared
/// default; `PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS` overrides it for live
/// drills/tests that cannot wait 5 minutes.
pub const APPROVAL_BRIDGE_TIMEOUT: Duration = Duration::from_secs(300);

/// Resolve the effective approval TTL (env override or the default).
#[must_use]
pub fn approval_bridge_timeout() -> Duration {
    std::env::var("PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(APPROVAL_BRIDGE_TIMEOUT, Duration::from_secs)
}

/// One pending approval as the frontend sees it.
///
/// FE-A5 status: this carries what the server honestly has — the bridge
/// id, the summary, the expiry, the operation digest the approval is
/// bound to, and now the asker's `scope` + `risk` disclosure (what the
/// call touches, its own risk tier). The decision token still has NO
/// server source; none is invented here, and that gap stays recorded in
/// `docs/uat/CLAUDE-CODE-PARITY.md` until the contract grows it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ApprovalNotice {
    /// Bridge id the frontend answers with.
    pub approval: String,
    /// What wants to run.
    pub summary: String,
    /// Epoch millis when it stops being answerable.
    pub expires_at: u64,
    /// Hash of the exact operation the decision binds to (from the
    /// asker's `ApprovalAsk`); a decision made against this digest is
    /// replayable and mismatch-proof at dispatch recheck.
    pub operation_hash: String,
    /// What the call touches (the command head for `run`, the path for
    /// write/edit), as the asking tool disclosed it.
    pub scope: String,
    /// The asking tool's own risk tier for this operation.
    pub risk: Risk,
}

/// The answer a frontend posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
pub enum ApprovalAnswer {
    /// Permit once.
    Allow,
    /// Reject.
    Reject,
}

/// Failure of a gateway operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GatewayError {
    /// Unknown agent (the wire maps it to 404).
    #[error("unknown agent")]
    UnknownAgent,
    /// The session store refused. An unknown session is the wire's 404
    /// (the caller named a resource that does not exist); any other
    /// refusal — persistence, wire, reentrancy — is the wire's 503,
    /// because the store may fail without the caller having done
    /// anything wrong.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
}

/// The registry's errors map faithfully: an unknown-agent refusal is
/// the gateway's unknown-agent error, a session-store refusal carries
/// the store's own error — never swallowed into a 404.
impl From<RegistryError> for GatewayError {
    fn from(error: RegistryError) -> Self {
        match error {
            RegistryError::UnknownAgent => Self::UnknownAgent,
            RegistryError::Session(session) => Self::Session(session),
            // A future registry variant (`#[non_exhaustive]`) is still
            // the server's, never the client's missing resource: it
            // lands in the store's error class carrying the registry's
            // own message.
            other => Self::Session(SessionError::Persistence {
                detail: other.to_string(),
            }),
        }
    }
}

/// Who applies a runtime permission-mode switch: the composition root
/// hands the gateway this seam AS DATA, so the gateway never names the
/// policy engine. `Err` names the refusal (an unknown mode, or a mode
/// the switch refuses in this posture) — the wire maps it to 400.
pub type ModeSwitch = dyn Fn(&str) -> Result<(), String> + Send + Sync;

/// Everything the handlers share.
pub struct GatewayState {
    /// Session store (create + event reads).
    pub sessions: Arc<dyn SessionStore>,
    /// Agent registry (idempotent admission) — the CONTRACT seam, so any
    /// implementation can sit underneath the gateway.
    pub agents: Arc<dyn AgentRegistry>,
    /// The driver turns run through (spawned tasks) — the CONTRACT seam,
    /// so any implementation can sit underneath the gateway.
    pub driver: Arc<dyn TurnDriver>,
    /// Static bearer token; `None` disables auth (tests, loopback).
    /// Gate detail, not API: the router reads it at assembly, nothing
    /// outside this crate may.
    pub(crate) token: Option<String>,
    /// The principal every authenticated caller maps to in M1.
    pub principal: PrincipalId,
    pending: Mutex<BTreeMap<String, PendingBridge>>,
    notices: tokio::sync::broadcast::Sender<ApprovalNotice>,
    /// Post-turn context compaction (None until attached) — the
    /// CONTRACT seam.
    compaction: Option<Arc<dyn Compactor>>,
    /// The runtime permission-mode switch (None until attached): the
    /// `POST /v1/mode` route forwards mode names to it.
    mode_switch: Option<Arc<ModeSwitch>>,
}

impl std::fmt::Debug for PendingBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingBridge").finish_non_exhaustive()
    }
}

struct PendingBridge {
    reply: std::sync::mpsc::SyncSender<ApprovalAnswer>,
    notice: ApprovalNotice,
    /// The asking tool's session — how a turn cancel finds the asks
    /// still waiting for THIS turn (the asker knows its session; agent
    /// identity is the registry's, one mapping away).
    session: SessionId,
}

impl std::fmt::Debug for GatewayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayState")
            .field("token", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

impl GatewayState {
    /// Build over the live services. `token` is the static bearer token
    /// requests must present; `None` leaves every route open.
    #[must_use]
    pub fn new(
        sessions: Arc<dyn SessionStore>,
        agents: Arc<dyn AgentRegistry>,
        driver: Arc<dyn TurnDriver>,
        token: Option<String>,
    ) -> Self {
        let (notices, _) = tokio::sync::broadcast::channel(64);
        Self {
            sessions,
            agents,
            driver,
            token,
            principal: PrincipalId("operator".to_owned()),
            pending: Mutex::new(BTreeMap::new()),
            notices,
            compaction: None,
            mode_switch: None,
        }
    }

    /// Subscribe to approval notices.
    #[must_use]
    pub fn approval_feed(&self) -> tokio::sync::broadcast::Receiver<ApprovalNotice> {
        self.notices.subscribe()
    }

    /// The currently pending approvals, snapshot form. This is the
    /// reliable consumption contract (polling); the SSE feed is
    /// best-effort live push on top. An ask past its expiry is
    /// unanswerable — the bridge denies it — so it does not render here
    /// as pending (round 3: a timed-out, durably denied approval must
    /// not be advertised forever).
    ///
    /// # Panics
    ///
    /// Panics if the approval bridge lock is poisoned.
    pub fn pending_approvals(&self) -> Vec<ApprovalNotice> {
        let now = now_millis().0;
        self.pending
            .lock()
            .expect("approval bridge lock poisoned")
            .values()
            .filter(|bridge| bridge.notice.expires_at > now)
            .map(|bridge| bridge.notice.clone())
            .collect()
    }

    /// The decider installed as the tool-shell global: register a pending
    /// approval, announce it, and block (bounded) for the human answer.
    /// Timeout — or any wiring failure — is deny.
    #[must_use]
    pub fn decider_bridge(self: &Arc<Self>) -> Arc<HumanDecider> {
        Arc::new(HumanDecider {
            gateway: Arc::clone(self),
        })
    }

    /// A human answered a pending approval: true when the answer was
    /// delivered (unknown ids and double answers are idempotent no-ops).
    ///
    /// # Panics
    ///
    /// Panics if the approval bridge lock is poisoned.
    pub fn respond(&self, approval: &str, answer: ApprovalAnswer) -> bool {
        let pending = self
            .pending
            .lock()
            .expect("approval bridge lock poisoned")
            .remove(approval);
        match pending {
            Some(bridge) => bridge.reply.send(answer).is_ok(),
            None => false,
        }
    }

    /// Reject every ask still waiting for `session`'s turn (CC-B-13:
    /// a cancelled turn must not leave an approval hanging). Each
    /// rejected bridge unblocks the tool thread, which then records the
    /// durable `ApprovalEvent::Decided{rejected}` through the approval
    /// service — the same deny path a human "reject" takes. Returns how
    /// many asks were rejected.
    ///
    /// # Panics
    ///
    /// Panics if the approval bridge lock is poisoned.
    pub fn reject_pending_for(&self, session: &SessionId) -> usize {
        let mut pending = self.pending.lock().expect("approval bridge lock poisoned");
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, bridge)| &bridge.session == session)
            .map(|(approval, _)| approval.clone())
            .collect();
        let mut count = 0;
        for id in ids {
            if let Some(bridge) = pending.remove(&id) {
                // A send fails only when the asking thread is already
                // gone; either way nothing is left pending here.
                let _ = bridge.reply.send(ApprovalAnswer::Reject);
                count += 1;
            }
        }
        count
    }

    /// Create a fresh session.
    ///
    /// # Errors
    ///
    /// [`GatewayError::Session`] when the store refuses.
    pub fn create_session(&self) -> Result<SessionId, GatewayError> {
        Ok(self.sessions.create(None, now_millis())?.id())
    }

    /// Create an agent with its session.
    ///
    /// # Errors
    ///
    /// [`GatewayError::UnknownAgent`] when the registry refuses the
    /// creation, [`GatewayError::Session`] when the registry's session
    /// store refuses — the store's own error is carried, never
    /// swallowed into a 404.
    pub fn create_agent(&self) -> Result<AgentId, GatewayError> {
        let entry = self.agents.create(self.principal.clone(), now_millis())?;
        Ok(entry.id)
    }

    /// Submit a user message idempotently; when first-admitted, spawn the
    /// turn. Returns whether this call admitted (true) or replayed
    /// (false — the original admission still stands).
    ///
    /// # Errors
    ///
    /// [`GatewayError::UnknownAgent`] for an unknown agent,
    /// [`GatewayError::Session`] when the registry's session store
    /// refuses — the store's own error is carried, never swallowed
    /// into a 404.
    pub fn submit_message(
        self: &Arc<Self>,
        agent: &AgentId,
        command_id: CommandId,
        text: String,
    ) -> Result<bool, GatewayError> {
        let entry = self.agents.get(agent)?;
        let admission = self.agents.submit(AdmittedCommand {
            principal: self.principal.clone(),
            agent: AgentId(agent.0),
            command: command_id,
        })?;
        if admission == Admission::Duplicate {
            return Ok(false);
        }
        let driver = Arc::clone(&self.driver);
        let agent = AgentId(agent.0);
        let agent_id = agent.0;
        let session = entry.session;
        let gateway = Arc::clone(self);
        tokio::spawn(async move {
            // A crash can leave the previous turn open: the driver
            // refuses to nest (fail-closed admission). Self-heal — finish
            // the stranded turn first, then run this message as its own
            // turn: it was never admitted, and dropping it would
            // silently lose the user's ask.
            let outcome = match driver.run_turn(agent.clone(), &session, &text).await {
                Err(TurnError::TurnOpen { turn }) => {
                    warn_operator(&format!(
                        "gateway: turn {turn:?} is still open (previous crash); \
                         resuming it before the new message"
                    ));
                    match driver.resume(agent.clone(), &session).await {
                        Ok(_) => driver.run_turn(agent, &session, &text).await,
                        Err(resume_error) => Err(resume_error),
                    }
                }
                outcome => outcome,
            };
            // A swallowed failure here strands the user on a silent
            // session: log it, and surface a durable note on the agent's
            // log so frontends (and the next turn) see why the turn
            // died. Cancellations are settle reasons, not errors, so
            // they never produce a note.
            if let Err(error) = outcome {
                warn_operator(&format!(
                    "gateway: turn for agent {agent_id} failed: {error}"
                ));
                ledger_session_note(
                    gateway.sessions.as_ref(),
                    &session,
                    &format!("turn failed: {error}"),
                    "the failed-turn",
                );
            }
            // Maintenance: compact when the session crossed the token
            // threshold (best-effort — never fails anything user-facing).
            // A failure is still NAMED durably: a persistently failing
            // compaction would otherwise drive the session into
            // context-length failures nobody can see.
            if let Some(compaction) = gateway.compaction.as_ref()
                && let Ok(handle) = gateway.sessions.open(&session)
                && compaction.should_compact(&handle)
                && let Err(error) = compaction.compact(&handle).await
            {
                warn_operator(&format!("gateway: compaction failed: {error}"));
                ledger_session_note(
                    gateway.sessions.as_ref(),
                    &session,
                    &format!("compaction failed: {error}"),
                    "the compaction-failure",
                );
            }
        });
        Ok(true)
    }

    /// The agent's session id (for frontends that follow events).
    ///
    /// # Errors
    ///
    /// [`GatewayError::UnknownAgent`] for an unknown agent,
    /// [`GatewayError::Session`] when the registry's session store
    /// refuses — the store's own error is carried, never swallowed
    /// into a 404.
    pub fn agent_session(&self, agent: &AgentId) -> Result<SessionId, GatewayError> {
        let entry = self.agents.get(agent)?;
        Ok(entry.session)
    }

    /// Cancel the agent's in-flight turn (CC-F-08 server side): flip the
    /// driver's token, then reject every ask still pending for the
    /// turn's session so a tool blocked on a human cannot outlive the
    /// turn it belongs to. The drive loop commits the honest
    /// `turn/end{reason:interrupted}`; the rejected asks settle through
    /// the asker's own deny path. `false` = no turn was running.
    ///
    /// # Errors
    ///
    /// [`GatewayError::UnknownAgent`] for an unknown agent,
    /// [`GatewayError::Session`] when the registry's session store
    /// refuses (the session lookup).
    ///
    /// # Panics
    ///
    /// Panics if the approval bridge lock is poisoned.
    pub fn cancel_turn(&self, agent: &AgentId) -> Result<bool, GatewayError> {
        let cancelled = self.driver.cancel_turn(agent);
        if cancelled {
            let session = self.agent_session(agent)?;
            self.reject_pending_for(&session);
        }
        Ok(cancelled)
    }

    /// Whether the agent's session has an open turn right now.
    ///
    /// # Errors
    ///
    /// [`GatewayError::UnknownAgent`] for an unknown agent,
    /// [`GatewayError::Session`] when the registry's session store or
    /// the session itself refuses — the store's own error is carried,
    /// never swallowed into a 404.
    pub fn agent_busy(&self, agent: &AgentId) -> Result<bool, GatewayError> {
        let entry = self.agents.get(agent)?;
        let session = self.sessions.open(&entry.session)?;
        let mut open = false;
        for event in session.events(None) {
            match event.data {
                SessionEventData::TurnStart { .. } => open = true,
                SessionEventData::TurnEnd { .. } => open = false,
                _ => {}
            }
        }
        Ok(open)
    }
}

/// The bridge decider: bash asks, humans answer.
pub struct HumanDecider {
    gateway: Arc<GatewayState>,
}

impl std::fmt::Debug for HumanDecider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HumanDecider").finish_non_exhaustive()
    }
}

impl ApprovalDecider for HumanDecider {
    fn decide(&self, ask: &ApprovalAsk) -> ApprovalDecision {
        let approval = uuid::Uuid::new_v4().to_string();
        let ttl = approval_bridge_timeout();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        // The asker's expiry and the bridge's TTL both bound answerability;
        // the notice advertises the tighter of the two — never a window
        // the bridge would deny anyway.
        let bridge_expires = now_millis()
            .0
            .saturating_add(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX));
        let notice = ApprovalNotice {
            approval,
            summary: ask.summary.clone(),
            expires_at: ask.expires_at.min(bridge_expires),
            operation_hash: ask.operation_hash.clone(),
            scope: ask.scope.clone(),
            risk: ask.risk,
        };
        let approval_id = notice.approval.clone();
        self.gateway
            .pending
            .lock()
            .expect("approval bridge lock poisoned")
            .insert(
                approval_id.clone(),
                PendingBridge {
                    reply: reply_tx,
                    notice: notice.clone(),
                    session: SessionId(ask.session.0),
                },
            );
        let _ = self.gateway.notices.send(notice);
        // Blocks the executor thread until answered, rejected by a turn
        // cancel, or timed out; timeout is deny either way.
        match reply_rx.recv_timeout(ttl) {
            Ok(ApprovalAnswer::Allow) => ApprovalDecision::AllowOnce,
            Ok(ApprovalAnswer::Reject) => ApprovalDecision::Reject,
            // The answer window closed with nobody answering — including
            // the sender side being gone (a concurrent `respond` already
            // removed the entry). The ask is durably denied, so the
            // bridge must leave the pending view: only `respond` and the
            // turn-cancel path removed entries before, so a timed-out
            // approval was advertised as pending forever (round 3).
            Err(_) => {
                self.gateway
                    .pending
                    .lock()
                    .expect("approval bridge lock poisoned")
                    .remove(&approval_id);
                ApprovalDecision::Reject
            }
        }
    }
}

/// Operator-facing warning channel for a turn the gateway spawned:
/// stderr is the one operator surface that works even when no frontend
/// is subscribed.
#[expect(
    clippy::print_stderr,
    reason = "a failed spawned turn must warn the operator, never vanish silently"
)]
fn warn_operator(message: &str) {
    eprintln!("{message}");
}

/// Ledger one durable `SystemMessage` note on a session (best-effort):
/// the model and every frontend see why something failed even when no
/// operator watches stderr. `note_kind` names the note in the warnings
/// ("the failed-turn", "the compaction-failure") so a refusal is still
/// diagnosable.
fn ledger_session_note(
    sessions: &dyn SessionStore,
    session: &SessionId,
    message: &str,
    note_kind: &str,
) {
    match sessions.open(session) {
        Ok(handle) => {
            let note = SessionEventData::SystemMessage {
                message: message.to_owned(),
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                },
            };
            if let Err(failure) = handle.append(vec![note], now_millis()) {
                warn_operator(&format!(
                    "gateway: cannot ledger {note_kind} note: {failure}"
                ));
            }
        }
        Err(failure) => {
            warn_operator(&format!(
                "gateway: cannot open the session for {note_kind} note: {failure}"
            ));
        }
    }
}

impl GatewayState {
    /// Attach post-turn compaction (maintenance — never fatal).
    #[must_use]
    pub fn with_compaction(mut self, service: Arc<dyn Compactor>) -> Self {
        self.compaction = Some(service);
        self
    }

    /// Attach the runtime permission-mode switch the composition root
    /// composed. Without one, `POST /v1/mode` honestly refuses: this
    /// gateway cannot switch modes.
    #[must_use]
    pub fn with_mode_switch(mut self, switch: Arc<ModeSwitch>) -> Self {
        self.mode_switch = Some(switch);
        self
    }

    /// Switch the permission mode at runtime (the `POST /v1/mode`
    /// route). `Err` when no switch is wired or the switch refuses the
    /// name — the wire maps both to 400 with this reason.
    ///
    /// # Errors
    ///
    /// No mode switch is wired into this gateway, or the wired switch
    /// refuses the mode name; the message is the client-safe reason.
    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        match &self.mode_switch {
            Some(switch) => switch(mode),
            None => Err("no mode switch is wired into this gateway".to_owned()),
        }
    }
}
