//! prax-agent-registry — agent identity, sessions, and idempotent
//! command admission.
//!
//! # What this crate is
//!
//! The registry plugin: it mints agents, gives each one a canonical
//! session (created through the session plugin, so the log rules hold),
//! and admits external commands **exactly once** per
//! `(principal, agent, command_id)` — a reconnecting or retrying client
//! never double-runs its command. The exactly-once record lives for the
//! lifetime of the process: it is memory, not durable state, so a
//! restart re-admits a retried id (durable admission is roadmap, not
//! shipped). Admission is a verdict only — there is no command queue
//! behind it. The gateway already drives turns directly, so the
//! once-documented "inbox pump" had no consumer and was removed;
//! `submit` records the verdict and the caller drives the command.
//!
//! Frontends submit through the gateway, which calls `submit` on the
//! contract's `AgentRegistry` seam — the trait this plugin implements
//! and publishes as `AgentRegistrySlot`.
//!
//! # Reading order
//!
//! 1. `registry` — `AgentRegistryService`, `AdmittedCommand`,
//!    `Admission`
//! 2. this module — the Cordis wiring (spawn **after** `session`); the
//!    publication is the CONTRACT slot `prax/agent-registry`
//!
//! # Quick tour
//!
//! ```
//! use prax_agent_registry::registry::{
//!     Admission, AdmittedCommand, AgentRegistryService,
//! };
//! use prax_contract::session::{AgentId};
//! use prax_contract::auth::{CommandId, PrincipalId};
//! use prax_contract::session::{SessionStore, now_millis};
//! use prax_sessions::core::{InMemorySink, SessionCore};
//! use std::sync::Arc;
//!
//! let sessions: Arc<dyn SessionStore> =
//!     Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
//! let registry = AgentRegistryService::new(sessions);
//! let agent = registry
//!     .create(PrincipalId("alice".to_owned()), now_millis())
//!     .expect("creates");
//!
//! let command = AdmittedCommand {
//!     principal: PrincipalId("alice".to_owned()),
//!     agent: agent.id,
//!     command: CommandId("cmd-1".to_owned()),
//! };
//! assert_eq!(registry.submit(command.clone()).unwrap(), Admission::Admitted);
//! assert_eq!(
//!     registry.submit(command).unwrap(),
//!     Admission::Duplicate,
//!     "the replay is not re-admitted"
//! );
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-agent-registry
//! cargo clippy -p prax-agent-registry --all-targets -- -D warnings
//! ```

pub mod registry;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::session::{AgentRegistrySlot, SessionStoreSlot};

use crate::registry::AgentRegistryService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("agent-registry plugin failed: {0}")]
pub struct AgentRegistryPluginError(pub String);

/// Cordis plugin publishing the registry. Resolve it **after** the session
/// plugin: apply-time it looks up the `prax/session-store` service and
/// fails closed when it is missing.
#[derive(Debug, Clone, Default)]
pub struct AgentRegistryPlugin;

/// Prepared input: nothing to seal (the session core is resolved live).
#[derive(Debug, Default)]
pub struct AgentRegistryInput;

impl Plugin for AgentRegistryPlugin {
    type Config = ();
    type Input = AgentRegistryInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = AgentRegistryPluginError;

    fn prepare(&self, (): ()) -> Result<AgentRegistryInput, std::convert::Infallible> {
        Ok(AgentRegistryInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; service resolution is synchronous"
    )]
    async fn apply(
        &self,
        ctx: Context,
        _input: &AgentRegistryInput,
    ) -> Result<(), Self::ApplyError> {
        let sessions = ctx.try_service::<SessionStoreSlot>().map_err(|error| {
            AgentRegistryPluginError(format!(
                "agents need a session store; spawn the session plugin first: {error}"
            ))
        })?;
        let service = Arc::new(AgentRegistryService::new(Arc::clone(&sessions.store)));
        // The CONTRACT slot goes into the rendezvous (`prax/agent-registry`):
        // the gateway resolves `AgentRegistrySlot` and sees only the trait —
        // never this crate's concrete registry. Move-and-coerce: `Arc::clone`
        // would infer T before the unsizing coercion and fail to typecheck.
        let registry = service;
        let registry: Arc<dyn prax_contract::session::AgentRegistry> = registry;
        let _publication = ctx
            .provide(Arc::new(AgentRegistrySlot { registry }))
            .map_err(|error| AgentRegistryPluginError(error.to_string()))?;
        Ok(())
    }
}
