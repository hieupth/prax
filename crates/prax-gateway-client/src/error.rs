//! The client's error vocabulary.

use thiserror::Error;

/// One call to the gateway failed. The SSE stream surfaces the same
/// vocabulary as stream items, so a long-lived subscription degrades
/// into an error item instead of panicking.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GatewayError {
    /// The gateway answered with a non-2xx status; the body is the raw
    /// refusal text (usually a `{"error": ...}` JSON object).
    #[error("gateway returned {status}: {body}")]
    Api {
        /// The HTTP status the gateway answered with.
        status: u16,
        /// The raw response body.
        body: String,
    },
    /// The HTTP layer itself failed: connect, reset, or an unreadable
    /// response body.
    #[error("gateway transport: {0}")]
    Transport(#[from] reqwest::Error),
    /// The gateway answered 2xx but its payload was not the protocol
    /// this build speaks (a shape mismatch, or an event line that is not
    /// a valid wire envelope where one is required).
    #[error("gateway sent malformed wire: {0}")]
    Wire(String),
}

/// Map a `reqwest` failure to the honest variant: a body that arrived
/// but could not decode is the gateway's wire, not the network's.
pub(crate) fn decode_error(error: reqwest::Error) -> GatewayError {
    if error.is_decode() {
        GatewayError::Wire(error.to_string())
    } else {
        GatewayError::Transport(error)
    }
}
