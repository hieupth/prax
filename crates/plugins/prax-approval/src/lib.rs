//! prax-approval — human approval of exact-effect operations.
//!
//! # What this crate is
//!
//! The approval plugin: before a dangerous effect runs, the executor asks
//! for a decision here. The rules that make approvals trustworthy:
//!
//! - **durable before visible** — the request is committed to the session
//!   log (which fsyncs) *before* any approver can be asked; a crash cannot
//!   lose the record of what was pending;
//! - **exactly one decision** — two racing approvers produce one terminal
//!   decision and one `AlreadyDecided`; there is no second allow;
//! - **decisions survive a restart** — the recorded facts are replayed
//!   from the ledger on first access per session, so a fresh service
//!   over an existing store inherits what was decided;
//! - **expiry is deny** — an unanswered request past its expiry is
//!   terminal deny, and asking about it again cannot revive it;
//! - **recheck at dispatch** — the executor re-validates the decision
//!   against the *exact* operation hash and the clock right before
//!   dispatch; a decision for another payload, or a stale approval,
//!   never authorizes anything.
//!
//! # Reading order
//!
//! 1. [`approval`] — `ApprovalService`, `ApprovalRequest`,
//!    `DecisionOutcome`, `Recheck`
//! 2. this module — the Cordis wiring (spawn after `session`)
//!
//! # Quick tour
//!
//! ```
//! use prax_approval::approval::{
//!     ApprovalRequest, ApprovalService, Decision, DecisionOutcome, Recheck,
//! };
//! use prax_contract::approval::{ApprovalId};
//! use prax_contract::auth::{PrincipalId};
//! use prax_contract::session::{SessionId};
//! use prax_contract::session::Timestamp;
//! use prax_contract::session::SessionStore;
//! use prax_contract::session::now_millis;
//! use prax_sessions::core::{InMemorySink, SessionCore};
//! use std::sync::Arc;
//!
//! let sessions: Arc<dyn SessionStore> =
//!     Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
//! let service = ApprovalService::new(Arc::clone(&sessions));
//! let session = sessions.create(None, now_millis()).expect("session");
//!
//! let request = ApprovalRequest {
//!     principal: PrincipalId("alice".to_owned()),
//!     operation_hash: "deadbeef".to_owned(),
//!     summary: "rm -rf ./build".to_owned(),
//!     expires_after_ms: 60_000,
//! };
//! let pending = service.request(&session.id(), request, now_millis()).expect("records");
//!
//! // A human allows it once; the dispatch recheck must still match the
//! // exact payload and the clock.
//! let outcome = service
//!     .decide(&session.id(), &pending.approval, Decision::AllowOnce, now_millis())
//!     .expect("first decision wins");
//! assert!(matches!(outcome, DecisionOutcome::Decided { .. }));
//! assert_eq!(
//!     service.recheck(&session.id(), &pending.approval, "deadbeef", now_millis()),
//!     Recheck::Allow,
//! );
//! assert_eq!(
//!     service.recheck(&session.id(), &pending.approval, "other-hash", now_millis()),
//!     Recheck::HashMismatch,
//! );
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-approval
//! cargo clippy -p prax-approval --all-targets -- -D warnings
//! ```

pub mod approval;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::service::Approval as ApprovalName;
use prax_contract::session::SessionStoreSlot;

use crate::approval::ApprovalService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("approval plugin failed: {0}")]
pub struct ApprovalPluginError(pub String);

/// Cordis plugin publishing the approval service over the session core.
/// Spawn **after** `session`; audit records land in the session log.
#[derive(Debug, Clone, Default)]
pub struct ApprovalPlugin;

/// Prepared input: nothing to seal (the session core resolves live).
#[derive(Debug, Default)]
pub struct ApprovalInput;

impl Plugin for ApprovalPlugin {
    type Config = ();
    type Input = ApprovalInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ApprovalPluginError;

    fn prepare(&self, (): ()) -> Result<ApprovalInput, std::convert::Infallible> {
        Ok(ApprovalInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; service resolution is synchronous"
    )]
    async fn apply(&self, ctx: Context, _input: &ApprovalInput) -> Result<(), Self::ApplyError> {
        let sessions = ctx.try_service::<SessionStoreSlot>().map_err(|error| {
            ApprovalPluginError(format!(
                "approvals audit into a session log; spawn the session plugin first: {error}"
            ))
        })?;
        let service = Arc::new(ApprovalService::new(Arc::clone(&sessions.store)));
        let _publication = ctx
            .provide(Arc::clone(&service))
            .map_err(|error| ApprovalPluginError(error.to_string()))?;
        // The CONTRACT seam goes beside the concrete service
        // (`prax/approval-ledger`): the asking tool resolves
        // `ApprovalLedgerSlot` and sees only the trait — never this
        // crate's concrete engine. Move-and-coerce: `Arc::clone` would
        // infer T before the unsizing coercion and fail to typecheck.
        let ledger = Arc::clone(&service);
        let ledger: Arc<dyn prax_contract::approval::ApprovalLedger> = ledger;
        let _ledger_publication = ctx
            .provide(Arc::new(prax_contract::approval::ApprovalLedgerSlot {
                ledger,
            }))
            .map_err(|error| ApprovalPluginError(error.to_string()))?;
        let _ = <ApprovalName as cordis_core::Service>::NAME;
        Ok(())
    }
}
