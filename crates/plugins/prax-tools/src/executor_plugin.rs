//! prax-tool-executor-native — batch tool execution.
//!
//! # What this crate is
//!
//! The `prax/tool-executor` service: one batch in, results out, in
//! **model order**. Scheduling follows the first call's definition —
//! parallel-safe calls run in a bounded thread pool, exclusive calls run
//! alone as a barrier for the whole batch. Every call resolves through
//! the batch's frozen snapshot; a stale snapshot fails the batch closed
//! instead of half-dispatching.
//!
//! # Reading order
//!
//! 1. `executor` — `ToolExecutorService::execute`, `SettledCall`
//! 2. this module — the Cordis wiring (resolve after `tools`)
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-executor-native
//! cargo clippy -p prax-tool-executor-native --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use cordis_core::{Context, Plugin};

use crate::executor::ToolExecutorService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-executor plugin failed: {0}")]
pub struct ToolExecutorPluginError(pub String);

/// Cordis plugin publishing the executor. Resolve after `tools`.
#[derive(Debug, Clone, Default)]
pub struct ToolExecutorPlugin {
    max_parallel: usize,
}

/// Prepared input: the sealed parallelism bound.
#[derive(Debug)]
pub struct ToolExecutorInput {
    max_parallel: usize,
}

impl ToolExecutorPlugin {
    /// Publish with an explicit parallelism bound.
    #[must_use]
    pub fn new(max_parallel: usize) -> Self {
        Self { max_parallel }
    }
}

impl Plugin for ToolExecutorPlugin {
    type Config = ();
    type Input = ToolExecutorInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolExecutorPluginError;

    fn prepare(&self, (): ()) -> Result<ToolExecutorInput, std::convert::Infallible> {
        Ok(ToolExecutorInput {
            max_parallel: if self.max_parallel == 0 {
                4
            } else {
                self.max_parallel
            },
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ToolExecutorInput) -> Result<(), Self::ApplyError> {
        // The registry arrives through the CONTRACT slot (`prax/tool-registry`,
        // published by the `tools` plugin): this executor consumes the trait,
        // so any registry implementation can sit underneath it.
        let registry_slot = ctx
            .try_service::<prax_contract::tool::ToolRegistrySlot>()
            .map_err(|error| {
                ToolExecutorPluginError(format!(
                    "the executor consumes the tool registry; spawn `tools` first: {error}"
                ))
            })?;
        // The policy gate is contract-owned (`prax/policy-gate`,
        // published by the permission plugin): with it, EVERY dispatched
        // call passes the policy boundary; without it (bare test rigs
        // mounting no policy) the executor dispatches ungated.
        let service = match ctx
            .try_service::<prax_contract::tool::PolicyGateService>()
            .ok()
            .map(|slot| Arc::clone(&slot.gate))
        {
            Some(gate) => Arc::new(ToolExecutorService::with_gate(
                Arc::clone(&registry_slot.registry),
                input.max_parallel,
                gate,
            )),
            None => Arc::new(ToolExecutorService::new(
                Arc::clone(&registry_slot.registry),
                input.max_parallel,
            )),
        };
        // Published as the CONTRACT slot (`prax/tool-executor`): the loop
        // resolves `prax_contract::tool::ToolExecutorSlot` and never this crate.
        let _publication = ctx
            .provide(Arc::new(prax_contract::tool::ToolExecutorSlot {
                executor: service,
            }))
            .map_err(|error| ToolExecutorPluginError(error.to_string()))?;
        Ok(())
    }
}
