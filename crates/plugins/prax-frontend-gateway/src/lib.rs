//! prax-frontend-gateway — the authenticated face of a running prax.
//!
//! # What this crate is
//!
//! The gateway: the HTTP + SSE surface every frontend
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
//! 3. this module — the `router` convenience over a gateway state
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

use crate::http::GatewayRouter;
use crate::state::GatewayState;

/// Convenience: the axum router over a gateway state (used by the serve
/// binary and tests).
#[must_use]
pub fn router(state: Arc<GatewayState>) -> GatewayRouter {
    http::router(state)
}
