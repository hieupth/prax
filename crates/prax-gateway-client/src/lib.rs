//! The typed HTTP + SSE client for the prax frontend gateway.
//!
//! Every UI reaches the agent ONLY through the frontend gateway, over
//! HTTP (calls) and SSE (the event stream). This crate is that path,
//! typed: one [`GatewayClient`], the [`GatewayEvent`] vocabulary of the
//! stream, and nothing else. A frontend adds this crate (plus its UI
//! toolkit and [`prax_contract`]'s wire vocabulary, which the committed
//! stream frames ARE) and depends on no other prax crate.
//!
//! The routes mirror the gateway's public protocol:
//!
//! | client method | route |
//! |---|---|
//! | [`GatewayClient::create_session`] | `POST /v1/sessions` |
//! | [`GatewayClient::create_agent`] | `POST /v1/agents` |
//! | [`GatewayClient::create_agent_for`] | `POST /v1/sessions/{id}/agents` |
//! | [`GatewayClient::agent_status`] | `GET /v1/agents/{id}/status` |
//! | [`GatewayClient::submit_message`] | `POST /v1/agents/{id}/messages` |
//! | [`GatewayClient::cancel_turn`] | `POST /v1/agents/{id}/cancel` |
//! | [`GatewayClient::subscribe`] | `GET /v1/sessions/{id}/events` (SSE) |
//! | [`GatewayClient::session_events_json`] | `GET /v1/sessions/{id}/events.json` |
//! | [`GatewayClient::pending_approvals`] | `GET /v1/approvals/pending` |
//! | [`GatewayClient::respond_approval`] | `POST /v1/approvals/{id}/respond` |
//! | [`GatewayClient::set_mode`] | `POST /v1/mode` |
//!
//! Approval notices are NOT multiplexed into the session stream; the
//! gateway pushes them on their own `GET /v1/approvals` feed, and the
//! reliable contract is polling [`GatewayClient::pending_approvals`].

mod client;
mod error;
mod event;
mod sse;

pub use crate::client::AgentStatus;
pub use crate::client::ApprovalDecision;
pub use crate::client::EventPage;
pub use crate::client::GatewayClient;
pub use crate::client::MessageReceipt;
pub use crate::client::ModeState;
pub use crate::client::PendingApproval;
pub use crate::client::SessionSummary;
pub use crate::error::GatewayError;
pub use crate::event::GatewayEvent;
pub use crate::sse::SessionEventStream;

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<GatewayClient>();
    assert_send::<SessionEventStream>();
};
