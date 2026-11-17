//! prax-agent-registry — agent identity, sessions, and idempotent
//! command admission.
//!
//! # What this crate is
//!
//! The registry plugin: it mints agents, gives each one a canonical
//! session (created through the session plugin, so the log rules hold),
//! and admits external commands **exactly once** per
//! `(principal, agent, command_id)` — a reconnecting or retrying client
//! never double-runs its command.
//!
//! The agent loop (a later plugin) registers its factory lease here and
//! drains the inbox; frontends submit through the gateway, which calls
//! [`AgentRegistryService::submit`].
//!
//! # Reading order
//!
//! 1. `registry` — `AgentRegistryService`, `AdmittedCommand`,
//!    `Admission`
//! 2. this module — the Cordis wiring (spawn **after** `session`)
//!
//! # Quick tour
//!
//! ```
//! use prax_agent_registry::registry::{
//!     Admission, AdmittedCommand, AgentRegistryService,
//! };
//! use prax_contract::session::{AgentId};
//! use prax_contract::auth::{CommandId, PrincipalId};
//! use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
//! use std::sync::Arc;
//!
//! let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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
//! assert_eq!(registry.submit(command).unwrap(), Admission::Duplicate);
//! assert_eq!(registry.inbox_len(), 1, "the replay queued nothing");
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
use prax_contract::service::AgentRegistry as AgentRegistryName;
use prax_sessions::core::SessionCore;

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
        let session_core = ctx.try_service::<SessionCore>().map_err(|error| {
            AgentRegistryPluginError(format!(
                "agents need a session store; spawn the session plugin first: {error}"
            ))
        })?;
        let service = Arc::new(AgentRegistryService::new(session_core));
        let _publication = ctx
            .provide(service)
            .map_err(|error| AgentRegistryPluginError(error.to_string()))?;
        let _ = <AgentRegistryName as cordis_core::Service>::NAME;
        Ok(())
    }
}
