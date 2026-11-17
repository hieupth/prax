//! The approval-bridge seam: the `ask` verdict contract shared by the
//! tool that asks (bash) and whoever can answer (a gateway, a test, an
//! operator preset). Contract-owned so neither side depends on the
//! other (audit V-06).

use std::sync::Arc;

/// What a human (or an authorized client acting for one) may decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Permit this exact operation once.
    AllowOnce,
    /// Reject it.
    Reject,
}

/// How an `ask` verdict gets answered. Tests decide instantly; a
/// gateway rounds the request to a human.
pub trait ApprovalDecider: Send + Sync {
    /// Decide one pending request from its summary.
    fn decide(&self, summary: &str) -> Decision;
}

/// The publishable wrapper for an [`ApprovalDecider`] under the
/// `prax/approval-decider` slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does). The gateway publishes
/// it after boot; the shell's bash plugin consumes it at its own
/// apply — which runs LATER, so the ordering works without a global.
pub struct ApprovalDeciderService {
    /// The human-routing implementation.
    pub decider: Arc<dyn ApprovalDecider>,
}

impl std::fmt::Debug for ApprovalDeciderService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalDeciderService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for ApprovalDeciderService {
    const NAME: &'static str =
        <crate::service::ApprovalDeciderBridge as cordis_core::Service>::NAME;
}
