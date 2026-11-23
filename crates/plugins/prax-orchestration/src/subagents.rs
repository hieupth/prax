//! prax-subagents — child lifecycle: budgets, caps, one terminal.
//!
//! # What this crate is
//!
//! The `prax/subagent-manager` service: it owns child activations. A
//! child is its own agent with its own session — the parent never
//! writes into the child's log. The rules this crate enforces:
//!
//! - **intent is durable before the child starts** — the activation is
//!   a session event in the PARENT's log (subagent/activated) before
//!   any child runs;
//! - **budgets are reserved up front** — a child gets a step budget and
//!   a depth ceiling, both enforced, not advisory;
//! - **exactly one terminal settlement per activation** — racing
//!   completion vs cancellation produces one outcome, never two;
//! - **cancel cascades** — cancelling the parent cancels the children;
//!   recovery rebuilds lineage from durable events without resurrecting
//!   orphans.
//!
//! The in-process provider (a sibling crate) supplies the actual child
//! execution; this crate defines the seam and the bookkeeping.
//!
//! # Reading order
//!
//! 1. `manager` — `SubagentManagerService`, `ActivationSpec`,
//!    `ActivationHandle`, `Budget`
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-subagents
//! cargo clippy -p prax-subagents --all-targets -- -D warnings
//! ```

use cordis_core::{Context, Plugin};
use prax_sessions::core::SessionCore;

use crate::manager::SubagentManagerService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("subagents plugin failed: {0}")]
pub struct SubagentsPluginError(pub String);

/// The execution seam: how a child actually runs. The in-process
/// provider implements this over the shared `ReAct` driver; tests script
/// it.
pub trait ChildExecutor: Send + Sync {
    /// Run one child to its terminal settlement. Never rejects on
    /// child-level failure — infrastructure faults only. The job's
    /// `cancellation` token is the interrupt seam: the manager flips it
    /// via `SubagentManagerService::interrupt`, and the settle path
    /// records `SubagentStop::Aborted` for a flipped token whatever
    /// this run reports (executors observe it at entry today; mid-turn
    /// observation lands with RT-4).
    fn run(&self, job: crate::manager::ActivationJob) -> crate::manager::ChildOutcome;
}

/// Cordis plugin publishing the manager over the session core. Resolve
/// after `session`; the provider plugin (in-process) resolves after
/// this and installs its executor.
#[derive(Debug, Clone, Default)]
pub struct SubagentsPlugin;

/// Prepared input: nothing to seal (services resolve live).
#[derive(Debug, Default)]
pub struct SubagentsInput;

/// The published bundle: the manager plus its swappable executor slot.
pub struct SubagentService {
    /// The manager itself (`prax/subagent-manager`).
    pub manager: std::sync::Arc<SubagentManagerService>,
}

impl std::fmt::Debug for SubagentService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for SubagentService {
    const NAME: &'static str =
        <prax_contract::service::SubagentManager as cordis_core::Service>::NAME;
}

impl Plugin for SubagentsPlugin {
    type Config = ();
    type Input = SubagentsInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = SubagentsPluginError;

    fn prepare(&self, (): ()) -> Result<SubagentsInput, std::convert::Infallible> {
        Ok(SubagentsInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; resolution is synchronous"
    )]
    async fn apply(&self, ctx: Context, _input: &SubagentsInput) -> Result<(), Self::ApplyError> {
        let sessions = ctx.try_service::<SessionCore>().map_err(|error| {
            SubagentsPluginError(format!(
                "subagents ledger into a session store; spawn `session` first: {error}"
            ))
        })?;
        let _publication = ctx
            .provide(std::sync::Arc::new(SubagentService {
                manager: std::sync::Arc::new(SubagentManagerService::new(sessions)),
            }))
            .map_err(|error| SubagentsPluginError(error.to_string()))?;
        Ok(())
    }
}
