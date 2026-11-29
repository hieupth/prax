//! prax-frontend-gateway — the authenticated face of a running prax.
//!
//! # What this crate is
//!
//! The `prax/frontend-gateway` service: the HTTP + SSE surface every frontend
//! (TUI first) talks to. Its three jobs:
//!
//! - **admission is idempotent** — a message carries the client's
//!   `command_id`; replays (reconnects, retries) return `duplicate` and
//!   start nothing;
//! - **events.follow is gap-free** — the SSE stream replays committed
//!   events after the cursor, then attaches live; consumers deduplicate
//!   by `seq`, so a reconnect never misses a fact;
//! - **approvals round-trip** — an `ask` verdict from bash surfaces as a
//!   pending approval on the approvals stream; a human answers once via
//!   `POST /respond`; a timeout is deny.
//!
//! A successful HTTP response acknowledges **admission**, never
//! completion — the durable events are the truth. Authentication is a
//! static bearer token the composition root hands the plugin as data
//! (`None` leaves the routes open); the server binds loopback by
//! default. The crate's ONE environment read is the
//! `PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS` approval-TTL override — never
//! an auth input.
//!
//! # Reading order
//!
//! 1. [`state`] — `GatewayState`, the decider bridge, approval notices
//! 2. [`http`] — the router and every handler
//! 3. this module — the Cordis wiring
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-frontend-gateway
//! cargo clippy -p prax-frontend-gateway --all-targets -- -D warnings
//! ```

pub mod http;
pub mod state;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::approval::ApprovalLedgerSlot;
use prax_contract::session::{AgentRegistrySlot, SessionStoreSlot};

use crate::http::GatewayRouter;
use crate::state::GatewayState;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("gateway plugin failed: {0}")]
pub struct GatewayPluginError(pub String);

/// The published gateway handle: everything a frontend needs.
pub struct GatewayService {
    /// Shared state (handlers, decider bridge).
    pub state: Arc<GatewayState>,
}

impl std::fmt::Debug for GatewayService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for GatewayService {
    const NAME: &'static str =
        <prax_contract::service::FrontendGateway as cordis_core::Service>::NAME;
}

/// Cordis plugin bridging the live stack into an HTTP gateway. Resolve
/// after `session`, `agent-registry`, `approval`, and the agent loop;
/// `compaction` before it, when the posture has one. This is the ONE
/// boot path for the gateway: every dependency arrives through its
/// CONTRACT slot, and the plugin assembles and publishes the complete
/// gateway state. The bearer token is data the composition root hands
/// in — the only environment read anywhere in this crate is the
/// `PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS` approval-TTL override (see
/// [`state::approval_bridge_timeout`]); it never touches auth.
#[derive(Clone)]
pub struct GatewayPlugin {
    /// The static bearer token requests must present; `None` disables auth.
    token: Option<String>,
    /// The runtime permission-mode switch, handed in as data by the
    /// composition root (see [`state::ModeSwitch`]); `None` means
    /// `POST /v1/mode` honestly refuses.
    mode_switch: Option<Arc<state::ModeSwitch>>,
    /// The workspace-trust lift, handed in as data by the composition
    /// root (see [`state::TrustSwitch`]); `None` means `POST /v1/trust`
    /// honestly refuses.
    trust_switch: Option<Arc<state::TrustSwitch>>,
    /// The live-posture read, handed in as data by the composition root
    /// (see [`state::ModeStatusRead`]); `None` means `GET /v1/mode`
    /// honestly refuses.
    mode_status: Option<Arc<state::ModeStatusRead>>,
}

impl std::fmt::Debug for GatewayPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a secret: its presence is diagnosable, its
        // value never printed.
        f.debug_struct("GatewayPlugin")
            .field("token", &self.token.is_some())
            .field("mode_switch", &self.mode_switch.is_some())
            .field("trust_switch", &self.trust_switch.is_some())
            .field("mode_status", &self.mode_status.is_some())
            .finish()
    }
}

impl GatewayPlugin {
    /// Publish the gateway behind `token` — `None` leaves every route
    /// open (tests, loopback).
    #[must_use]
    pub fn new(token: Option<String>) -> Self {
        Self {
            token,
            mode_switch: None,
            trust_switch: None,
            mode_status: None,
        }
    }

    /// Attach the runtime permission-mode switch the composition root
    /// composed over its live policy: `POST /v1/mode` forwards mode
    /// names to it, so a headless operator (no TUI attached) switches
    /// the stack's posture over HTTP.
    #[must_use]
    pub fn with_mode_switch(mut self, switch: Arc<state::ModeSwitch>) -> Self {
        self.mode_switch = Some(switch);
        self
    }

    /// Attach the workspace-trust lift the composition root composed
    /// (persist record first, then lift the live policy): `POST
    /// /v1/trust` calls it, so a frontend trusts the workspace over
    /// HTTP with the same fail-closed order as the TUI's `/trust`.
    #[must_use]
    pub fn with_trust_switch(mut self, switch: Arc<state::TrustSwitch>) -> Self {
        self.trust_switch = Some(switch);
        self
    }

    /// Attach the live-posture read the composition root composed:
    /// `GET /v1/mode` reports what it returns, so a frontend renders
    /// its status line from the same cells the switches mutate.
    #[must_use]
    pub fn with_mode_status(mut self, read: Arc<state::ModeStatusRead>) -> Self {
        self.mode_status = Some(read);
        self
    }
}

/// Prepared input: nothing to seal (services resolve live).
#[derive(Debug, Default)]
pub struct GatewayInput;

impl Plugin for GatewayPlugin {
    type Config = ();
    type Input = GatewayInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = GatewayPluginError;

    fn prepare(&self, (): ()) -> Result<GatewayInput, std::convert::Infallible> {
        Ok(GatewayInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; the bridge installs synchronously"
    )]
    async fn apply(&self, ctx: Context, _input: &GatewayInput) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            GatewayPluginError(format!("gateway needs {what}; spawn its plugin first"))
        };
        let sessions = ctx
            .try_service::<SessionStoreSlot>()
            .map_err(|_| missing("a session store"))?;
        let agents = ctx
            .try_service::<AgentRegistrySlot>()
            .map_err(|_| missing("an agent registry"))?;
        // Fail closed without an approval ledger behind the asks this
        // gateway routes to humans — the slot the approval plugin
        // publishes beside its concrete service.
        ctx.try_service::<ApprovalLedgerSlot>()
            .map_err(|_| missing("an approval service"))?;
        // The driver arrives through the CONTRACT slot
        // (`prax/agent-driver-factory`): the gateway drives turns as a
        // `TurnDriver` and never names the agent-loop plugin.
        let driver_slot = ctx
            .try_service::<prax_contract::turn::TurnDriverSlot>()
            .map_err(|_| missing("the agent loop driver"))?;

        let mut state = GatewayState::new(
            Arc::clone(&sessions.store),
            Arc::clone(&agents.registry),
            Arc::clone(&driver_slot.driver),
            self.token.clone(),
        );
        // Post-turn compaction still rides the AGENT LOOP's turn
        // boundary alone — a second trigger there would compact every
        // served turn twice. What this gateway mounts is the OPERATOR's
        // manual compact (`POST /v1/sessions/{id}/compact`) over the
        // same CONTRACT compactor slot the loop carries; a boot that
        // wired no compactor leaves the route refusing honestly.
        if let Ok(slot) = ctx.try_service::<prax_contract::session::CompactorSlot>() {
            state = state.with_compactor(Arc::clone(&slot.compactor));
        }
        // The rewind route runs the rewind tool's invoke path through
        // the CONTRACT tool slots; a posture without them refuses.
        if let Ok(executor_slot) = ctx.try_service::<prax_contract::tool::ToolExecutorSlot>()
            && let Ok(registry_slot) = ctx.try_service::<prax_contract::tool::ToolRegistrySlot>()
        {
            state = state.with_tools(
                Arc::clone(&executor_slot.executor),
                Arc::clone(&registry_slot.registry),
            );
        }
        // The switches and the posture read are the composition root's
        // data: attach them when the boot wired them, so the mode/trust
        // routes reach the live policy without this plugin ever naming
        // the policy engine.
        if let Some(switch) = &self.mode_switch {
            state = state.with_mode_switch(Arc::clone(switch));
        }
        if let Some(switch) = &self.trust_switch {
            state = state.with_trust_switch(Arc::clone(switch));
        }
        if let Some(read) = &self.mode_status {
            state = state.with_mode_status(Arc::clone(read));
        }
        let state = Arc::new(state);
        // Route `ask` verdicts from the booted bash tool to humans.
        // The ask-verdict bridge publishes under the CONTRACT slot —
        // the builtin tools consume it without either plugin importing
        // the other.
        // MIGRATION(S9a): the builtin tools' apply is this seat's only
        // reader; S9a builds the gateway state in the composition root
        // and hands the decider to them directly.
        let _decider_publication = ctx
            .provide(Arc::new(prax_contract::approval::ApprovalDeciderService {
                decider: state.decider_bridge(),
            }))
            .map_err(|error| GatewayPluginError(error.to_string()))?;
        let _publication = ctx
            .provide(Arc::new(GatewayService {
                state: Arc::clone(&state),
            }))
            .map_err(|error| GatewayPluginError(error.to_string()))?;
        Ok(())
    }
}

/// Convenience: the axum router over a gateway state (used by the serve
/// binary and tests).
#[must_use]
pub fn router(state: Arc<GatewayState>) -> GatewayRouter {
    http::router(state)
}
