//! Error taxonomy and effect settlement (contract §1).
//!
//! Upstream expresses the settlement trichotomy only as repair-time string
//! codes (`TOOL_NOT_STARTED`, `TOOL_OUTCOME_UNKNOWN`). Prax makes it
//! first-class: an operation may be rejected before dispatch
//! ([`EffectStatus::NotStarted`]), settled
//! ([`EffectStatus::Succeeded`] / [`EffectStatus::Failed`]), or uncertain after
//! dispatch ([`EffectStatus::UnknownEffect`]). Unknown is **not** a failure
//! that is safe to retry.
//!
//! Serialization never carries an in-process `Internal` cause across the wire
//! (§1): a deserialized `Internal` holds a placeholder instead.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::private::PlainInternal;
use crate::session::{OperationId, SessionId, SessionSeq};
use crate::tool::Generation;

/// A message that is safe to show to an untrusted client. The constructor
/// cannot verify safety; the caller guarantees the content is sanitized.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SafeString(
    /// Sanitized message content.
    pub String,
);

impl fmt::Display for SafeString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable protocol violation code carried by [`Error::Protocol`]. Opaque to
/// the contract; classification belongs to the gateway wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProtocolCode(
    /// Stable code string.
    pub String,
);

impl fmt::Display for ProtocolCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reference to the permission scope a decision applied to (contract §1:
/// scope visibility is not authorization).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Scope(
    /// Opaque scope name.
    pub String,
);

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reference to the policy decision that produced a denial or an approval
/// (contract §6: approvals are rechecked against the operation hash and
/// current policy at dispatch).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicyRef(
    /// Opaque policy decision reference.
    pub String,
);

impl fmt::Display for PolicyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable provider failure code (contract §3). Open-ended by nature — it
/// names an upstream wire value, so it stays a newtype at the boundary
/// instead of a fabricated closed enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderFailureCode(
    /// Stable provider-specific code string.
    pub String,
);

impl fmt::Display for ProviderFailureCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a cancellation happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CancelCause {
    /// A client or operator requested cancellation.
    Requested,
    /// The host is shutting down.
    Shutdown,
    /// A deadline expired.
    Deadline,
    /// An ancestor (parent agent, workflow run) was cancelled.
    Ancestor,
}

/// Observed settlement evidence for an external operation. Opaque to the
/// contract; producers attach what they could actually observe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// What kind of receipt this is (provider exit status, HTTP status, …).
    pub kind: String,
    /// The observed evidence, stored losslessly.
    pub evidence: serde_json::Value,
}

/// The stable Prax error taxonomy (contract §1).
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The request itself is malformed or violates a documented invariant.
    #[error("invalid input: {detail}")]
    InvalidInput {
        /// What was wrong, in client-safe wording.
        detail: SafeString,
    },
    /// A required service is not currently available.
    #[error("service unavailable: {service}")]
    Unavailable {
        /// The unavailable service's name.
        service: Cow<'static, str>,
    },
    /// A protocol invariant was violated on a wire or plugin boundary.
    #[error("protocol violation: {code}")]
    Protocol {
        /// Stable code naming the violated invariant.
        code: ProtocolCode,
    },
    /// An operation exceeded its deadline.
    #[error("timed out after {after:?}")]
    Timeout {
        /// The budget that was exceeded.
        after: Duration,
    },
    /// The operation was cancelled before settlement.
    #[error("cancelled: {cause:?}")]
    Cancelled {
        /// Why it was cancelled.
        cause: CancelCause,
    },
    /// The caller is not authenticated.
    #[error("unauthorized")]
    Unauthorized,
    /// The caller is authenticated but not permitted for this scope.
    #[error("forbidden for scope {scope}")]
    Forbidden {
        /// The scope that was denied.
        scope: Scope,
    },
    /// The request conflicts with committed state (duplicate idempotency key,
    /// wrong expected version, …).
    #[error("conflict: {reason}")]
    Conflict {
        /// What conflicted, in client-safe wording.
        reason: SafeString,
    },
    /// A dispatched external process ran and reported failure through
    /// its own channel (a non-zero exit status). Distinct from
    /// [`Error::InvalidInput`]: the arguments were legal — the WORK
    /// failed, and the status code is the model's diagnostic.
    #[error("execution failed with exit code {exit_code}")]
    ExecutionFailed {
        /// The status code the process reported.
        exit_code: i32,
    },
    /// A handle outlived the registry's registration generation.
    #[error("stale generation, expected {expected:?}")]
    StaleGeneration {
        /// The registry's registration-counter generation the handle
        /// was minted in.
        expected: Generation,
    },
    /// The security policy denied the operation.
    #[error("denied by security policy {policy}")]
    SecurityDenied {
        /// The policy decision that denied it.
        policy: PolicyRef,
    },
    /// An operation was dispatched and its outcome cannot be established.
    /// Automatic retry is forbidden unless a provider-specific
    /// idempotency/reconciliation contract proves safety (contract §5).
    #[error("effect of operation {operation:?} is uncertain")]
    UnknownEffect {
        /// The uncertain operation.
        operation: OperationId,
        /// The last observation, if any.
        last_observed: Option<Receipt>,
    },
    /// Durable state failed a structural or checksum validation.
    #[error("data corruption in session {session:?} at seq {at:?}")]
    DataCorruption {
        /// The session whose log is damaged.
        session: SessionId,
        /// The event position where validation failed.
        at: SessionSeq,
    },
    /// An internal failure whose cause must not reach untrusted clients.
    #[error("internal error")]
    Internal {
        /// In-process cause; never serialized.
        cause: Arc<dyn std::error::Error + Send + Sync>,
    },
}

/// Lossless wire representation of [`Error`]. Variant names match the
/// taxonomy; `Internal` carries no cause across the boundary.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum WireRepr {
    /// `InvalidInput`.
    InvalidInput {
        /// Client-safe detail.
        detail: SafeString,
    },
    /// `Unavailable`.
    Unavailable {
        /// The unavailable service's name.
        service: String,
    },
    /// `Protocol`.
    Protocol {
        /// Stable code.
        code: ProtocolCode,
    },
    /// `Timeout`.
    Timeout {
        /// Budget exceeded.
        after: Duration,
    },
    /// `Cancelled`.
    Cancelled {
        /// Why cancelled.
        cause: CancelCause,
    },
    /// `Unauthorized`.
    Unauthorized,
    /// `Forbidden`.
    Forbidden {
        /// Denied scope.
        scope: Scope,
    },
    /// `Conflict`.
    Conflict {
        /// Client-safe reason.
        reason: SafeString,
    },
    /// `ExecutionFailed`.
    ExecutionFailed {
        /// Reported status code.
        exit_code: i32,
    },
    /// `StaleGeneration`.
    StaleGeneration {
        /// Handle generation.
        expected: Generation,
    },
    /// `SecurityDenied`.
    SecurityDenied {
        /// Denying decision.
        policy: PolicyRef,
    },
    /// `UnknownEffect`.
    UnknownEffect {
        /// Uncertain operation.
        operation: OperationId,
        /// Last observation.
        last_observed: Option<Receipt>,
    },
    /// `DataCorruption`.
    DataCorruption {
        /// Damaged session.
        session: SessionId,
        /// Failure position.
        at: SessionSeq,
    },
    /// `Internal`, sanitized.
    Internal,
}

impl From<&Error> for WireRepr {
    fn from(error: &Error) -> Self {
        match error {
            Error::InvalidInput { detail } => Self::InvalidInput {
                detail: detail.clone(),
            },
            Error::Unavailable { service } => Self::Unavailable {
                service: service.clone().into_owned(),
            },
            Error::Protocol { code } => Self::Protocol { code: code.clone() },
            Error::Timeout { after } => Self::Timeout { after: *after },
            Error::Cancelled { cause } => Self::Cancelled { cause: *cause },
            Error::Unauthorized => Self::Unauthorized,
            Error::Forbidden { scope } => Self::Forbidden {
                scope: scope.clone(),
            },
            Error::Conflict { reason } => Self::Conflict {
                reason: reason.clone(),
            },
            Error::ExecutionFailed { exit_code } => Self::ExecutionFailed {
                exit_code: *exit_code,
            },
            Error::StaleGeneration { expected } => Self::StaleGeneration {
                expected: *expected,
            },
            Error::SecurityDenied { policy } => Self::SecurityDenied {
                policy: policy.clone(),
            },
            Error::UnknownEffect {
                operation,
                last_observed,
            } => Self::UnknownEffect {
                operation: operation.clone(),
                last_observed: last_observed.clone(),
            },
            Error::DataCorruption { session, at } => Self::DataCorruption {
                session: session.clone(),
                at: *at,
            },
            Error::Internal { .. } => Self::Internal,
        }
    }
}

impl From<WireRepr> for Error {
    fn from(repr: WireRepr) -> Self {
        match repr {
            WireRepr::InvalidInput { detail } => Self::InvalidInput { detail },
            WireRepr::Unavailable { service } => Self::Unavailable {
                service: Cow::Owned(service),
            },
            WireRepr::Protocol { code } => Self::Protocol { code },
            WireRepr::Timeout { after } => Self::Timeout { after },
            WireRepr::Cancelled { cause } => Self::Cancelled { cause },
            WireRepr::Unauthorized => Self::Unauthorized,
            WireRepr::Forbidden { scope } => Self::Forbidden { scope },
            WireRepr::Conflict { reason } => Self::Conflict { reason },
            WireRepr::ExecutionFailed { exit_code } => Self::ExecutionFailed { exit_code },
            WireRepr::StaleGeneration { expected } => Self::StaleGeneration { expected },
            WireRepr::SecurityDenied { policy } => Self::SecurityDenied { policy },
            WireRepr::UnknownEffect {
                operation,
                last_observed,
            } => Self::UnknownEffect {
                operation,
                last_observed,
            },
            WireRepr::DataCorruption { session, at } => Self::DataCorruption { session, at },
            WireRepr::Internal => Self::Internal {
                cause: Arc::new(PlainInternal),
            },
        }
    }
}

/// Equality goes through the wire representation: two errors are equal
/// when their client-visible content is equal. The `Internal` cause is
/// ignored by design — it never crosses the boundary.
impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        WireRepr::from(self) == WireRepr::from(other)
    }
}

impl Serialize for Error {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireRepr::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Error {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        WireRepr::deserialize(deserializer).map(Self::from)
    }
}

mod private {
    use std::fmt;

    /// Placeholder cause attached when an `Internal` error is deserialized;
    /// the original in-process cause never crosses the wire.
    #[derive(Debug)]
    pub(super) struct PlainInternal;

    impl fmt::Display for PlainInternal {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("internal error (cause withheld at the wire boundary)")
        }
    }

    impl std::error::Error for PlainInternal {}
}

impl EffectStatus {
    /// Whether this settlement says the effect's outcome is uncertain
    /// (`UnknownEffect`) — the state callers must never guess past.
    #[must_use]
    pub fn is_uncertain(&self) -> bool {
        matches!(self, Self::UnknownEffect { .. })
    }
}

/// Settlement state of one external operation (contract §1, §5).
/// # Examples
///
/// ```
/// use prax_contract::error::{EffectStatus, Receipt};
/// use prax_contract::session::OperationId;
///
/// let outcomes = [
///     EffectStatus::NotStarted,
///     EffectStatus::Succeeded {
///         receipt: Receipt {
///             kind: "exit".to_owned(),
///             evidence: serde_json::json!({ "code": 0 }),
///         },
///     },
///     EffectStatus::UnknownEffect {
///         operation: OperationId(uuid::Uuid::new_v4()),
///         last_observed: None,
///     },
/// ];
/// for status in outcomes {
///     // Every known kind states what actually happened outside the process;
///     // the wildcard arm only exists because the enum is `non_exhaustive`.
///     let described = match status {
///         EffectStatus::NotStarted => "nothing happened",
///         EffectStatus::Succeeded { .. } => "observed success",
///         EffectStatus::Failed { .. } => "observed failure",
///         EffectStatus::UnknownEffect { .. } => "uncertain; do not blindly retry",
///         _ => "a future kind of settlement",
///     };
///     assert!(!described.is_empty());
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EffectStatus {
    /// Rejected before dispatch; nothing happened outside the process.
    NotStarted,
    /// Settled with an observed receipt.
    Succeeded {
        /// What was actually observed.
        receipt: Receipt,
    },
    /// Settled as failed with an observed receipt.
    Failed {
        /// The failure, in settlement terms.
        error: Error,
    },
    /// Dispatch may have happened and no receipt exists (contract §4: a
    /// crash after the dispatched marker but before observed settlement is
    /// conservatively `UnknownEffect`).
    UnknownEffect {
        /// The operation whose effect is uncertain.
        operation: OperationId,
        /// The last observation, if any.
        last_observed: Option<Receipt>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_round_trips_through_wire() {
        let error = Error::UnknownEffect {
            operation: OperationId(uuid::Uuid::new_v4()),
            last_observed: Some(Receipt {
                kind: "exit".to_owned(),
                evidence: serde_json::json!({ "code": 0 }),
            }),
        };
        let text = serde_json::to_string(&error).expect("serializes");
        let back: Error = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, error, "wire text was {text}");
    }

    #[test]
    fn internal_cause_is_withheld_at_the_wire() {
        let error = Error::Internal {
            cause: Arc::new(PlainInternal),
        };
        let text = serde_json::to_string(&error).expect("serializes");
        assert!(
            !text.contains("withheld at the wire boundary"),
            "cause leaked: {text}"
        );
        let back: Error = serde_json::from_str(&text).expect("deserializes");
        assert!(matches!(back, Error::Internal { .. }), "got {back:?}");
    }

    #[test]
    fn execution_failed_round_trips_and_names_the_status() {
        let error = Error::ExecutionFailed { exit_code: 42 };
        assert_eq!(error.to_string(), "execution failed with exit code 42");
        let text = serde_json::to_string(&error).expect("serializes");
        let back: Error = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, error, "wire text was {text}");
    }
}
