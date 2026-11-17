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
//! static bearer token (`PRAX_GATEWAY_TOKEN`); the server binds
//! loopback by default.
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
use prax_agent_registry::registry::AgentRegistryService;
use prax_approval::approval::ApprovalService;
use prax_sessions::core::SessionCore;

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
/// after `session`, `agent-registry`, `approval`, and the agent loop.
/// This is the ONE boot path for the gateway: the host passes the
/// compaction service it built (the host owns the model route); the
/// plugin assembles and publishes the complete gateway state.
#[derive(Clone, Default)]
pub struct GatewayPlugin {
    /// Post-turn context compaction attached to the published state
    /// when present.
    compaction: Option<Arc<prax_compaction::compact::CompactionService>>,
}

/// Prepared input: nothing to seal (services resolve live).
#[derive(Debug, Default)]
pub struct GatewayInput;

impl std::fmt::Debug for GatewayPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayPlugin")
            .field("has_compaction", &self.compaction.is_some())
            .finish_non_exhaustive()
    }
}

impl GatewayPlugin {
    /// Build with the host-provided compaction service.
    #[must_use]
    pub fn new(compaction: Option<Arc<prax_compaction::compact::CompactionService>>) -> Self {
        Self { compaction }
    }
}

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
            .try_service::<SessionCore>()
            .map_err(|_| missing("a session store"))?;
        let agents = ctx
            .try_service::<AgentRegistryService>()
            .map_err(|_| missing("an agent registry"))?;
        let approvals = ctx
            .try_service::<ApprovalService>()
            .map_err(|_| missing("an approval service"))?;
        let driver_service = ctx
            .try_service::<prax_durable_react_agent_loop::ReactDriverService>()
            .map_err(|_| missing("the agent loop driver"))?;

        let mut state = GatewayState::new(
            sessions,
            agents,
            approvals,
            Arc::clone(&driver_service.driver),
        );
        if let Some(compaction) = &self.compaction {
            state = state.with_compaction(Arc::clone(compaction));
        }
        let state = Arc::new(state);
        // Route `ask` verdicts from the booted bash tool to humans.
        // The ask-verdict bridge publishes under the CONTRACT slot —
        // the shell consumes it without either plugin importing the
        // other (audit V-06).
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
