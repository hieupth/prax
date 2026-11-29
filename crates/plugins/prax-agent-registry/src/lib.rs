//! prax-agent-registry — agent identity, sessions, and idempotent
//! command admission.
//!
//! # What this crate is
//!
//! The registry: it mints agents, gives each one a canonical session
//! (created through the session store, so the log rules hold), and
//! admits external commands **exactly once** per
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
//! contract's `AgentRegistry` trait — which [`AgentRegistryService`]
//! implements and the composition root hands out.
//!
//! # Reading order
//!
//! 1. `registry` — `AgentRegistryService`, `AdmittedCommand`,
//!    `Admission`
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

pub use crate::registry::AgentRegistryService;
