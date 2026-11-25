//! prax-session-checkpoint-policy — the effect-transaction rules:
//! intent → barrier → dispatch → receipt, classified honestly after any
//! crash.
//!
//! # What this crate is
//!
//! The checkpoint plugin: executors wrap every external effect in the
//! transaction this crate enforces. The ordered steps are the whole
//! safety story:
//!
//! ```text
//! intent (durable) → barrier (fsynced) → dispatch → receipt → settled (durable)
//! ```
//!
//! - **intent before anything**: the operation's identity, payload hash,
//!   actor, and parentage are committed *before* the effect runs;
//! - **barrier before dispatch**: the intent append is fsynced (the JSONL
//!   backend syncs every batch) before dispatch is allowed — a crash
//!   after dispatch can never lose the knowledge that it happened;
//! - **one settlement per operation**, in one of exactly four states;
//! - **honest classification**: given the evidence a restart finds
//!   (`dispatched?` `receipt?`), [`CheckpointPolicyService::classify`]
//!   returns `NotStarted` / `Succeeded|Failed` / `UnknownEffect` — an
//!   uncertain effect is never guessed into success or retried blindly.
//!
//! # Reading order
//!
//! 1. `policy` — `CheckpointPolicyService`, `EffectPermit`,
//!    `classify`
//! 2. this module — the Cordis wiring (spawn after `session`)
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::error::PolicyRef;
//! use prax_contract::auth::PrincipalId;
//! use prax_contract::session::{AgentId, OperationId, SessionStore};
//! use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
//! use prax_sessions::checkpoint::{
//!     CheckpointPolicyService, Evidence,
//! };
//! use std::sync::Arc;
//!
//! let sessions: Arc<dyn SessionStore> =
//!     Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
//! let policy = CheckpointPolicyService::new(Arc::clone(&sessions));
//! let session = sessions.create(None, now_millis()).expect("session");
//!
//! let permit = policy
//!     .begin_effect(
//!         &session.id(),
//!         "hash-deadbeef",
//!         PrincipalId("alice".to_owned()),
//!         PolicyRef("policy:1".to_owned()),
//!         (AgentId(uuid::Uuid::new_v4()), session.id()),
//!         None,
//!         now_millis(),
//!     )
//!     .expect("intent recorded");
//! policy.mark_dispatched(&permit, now_millis()).expect("dispatch recorded");
//!
//! // A crash right after dispatch, with no receipt:
//! assert!(policy
//!     .classify(permit.operation, Evidence { dispatched: true, receipt: None })
//!     .is_uncertain());
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-session-checkpoint-policy
//! cargo clippy -p prax-session-checkpoint-policy --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::service::CheckpointPolicy as CheckpointPolicyName;
use prax_contract::session::SessionStoreSlot;

use crate::checkpoint::CheckpointPolicyService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("checkpoint-policy plugin failed: {0}")]
pub struct CheckpointPluginError(pub String);

/// Cordis plugin publishing the checkpoint policy over the session core.
/// Spawn **after** `session`.
#[derive(Debug, Clone, Default)]
pub struct CheckpointPolicyPlugin;

/// Prepared input: nothing to seal (the session core resolves live).
#[derive(Debug, Default)]
pub struct CheckpointPolicyInput;

impl Plugin for CheckpointPolicyPlugin {
    type Config = ();
    type Input = CheckpointPolicyInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = CheckpointPluginError;

    fn prepare(&self, (): ()) -> Result<CheckpointPolicyInput, std::convert::Infallible> {
        Ok(CheckpointPolicyInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; service resolution is synchronous"
    )]
    async fn apply(
        &self,
        ctx: Context,
        _input: &CheckpointPolicyInput,
    ) -> Result<(), Self::ApplyError> {
        let sessions = ctx.try_service::<SessionStoreSlot>().map_err(|error| {
            CheckpointPluginError(format!(
                "checkpoints live in the session log; spawn the session plugin first: {error}"
            ))
        })?;
        let service = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions.store)));
        let _publication = ctx
            .provide(Arc::clone(&service))
            .map_err(|error| CheckpointPluginError(error.to_string()))?;
        // The CONTRACT seam goes beside the concrete service
        // (`prax/effect-ledger`): effectful tools resolve
        // `EffectLedgerSlot` and see only the trait — never this crate's
        // concrete engine. Move-and-coerce: `Arc::clone` would infer T
        // before the unsizing coercion and fail to typecheck.
        let ledger = Arc::clone(&service);
        let ledger: Arc<dyn prax_contract::ledger::EffectLedger> = ledger;
        let _ledger_publication = ctx
            .provide(Arc::new(prax_contract::ledger::EffectLedgerSlot { ledger }))
            .map_err(|error| CheckpointPluginError(error.to_string()))?;
        let _ = <CheckpointPolicyName as cordis_core::Service>::NAME;
        Ok(())
    }
}
