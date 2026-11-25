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
//! 2. this module — the Cordis wiring (resolve after `tools`; the
//!    policy gate resolves at EXECUTE time, never at apply)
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
use crate::hooks::Hooks;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-executor plugin failed: {0}")]
pub struct ToolExecutorPluginError(pub String);

/// Cordis plugin publishing the executor. Resolve after `tools`.
#[derive(Debug, Clone, Default)]
pub struct ToolExecutorPlugin {
    max_parallel: usize,
    /// The operator's hooks (`prax.toml [hooks]`); `None` = the
    /// hook-less executor this plugin always published.
    hooks: Option<Hooks>,
}

/// Prepared input: the sealed parallelism bound and hook config.
#[derive(Debug)]
pub struct ToolExecutorInput {
    max_parallel: usize,
    hooks: Option<Hooks>,
}

impl ToolExecutorPlugin {
    /// Publish with an explicit parallelism bound.
    #[must_use]
    pub fn new(max_parallel: usize) -> Self {
        Self {
            max_parallel,
            hooks: None,
        }
    }

    /// Carry the operator's hooks onto the published executor: `pre_tool`
    /// vetoes before every dispatch, `post_tool` observes after every
    /// settlement. An empty [`Hooks`] normalizes to none — the published
    /// executor stays byte-identical to the hook-less one.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = if hooks.is_empty() { None } else { Some(hooks) };
        self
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
            hooks: self.hooks.clone(),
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
        // The policy gate resolves at EXECUTE time, from the live
        // runtime handle the service keeps (FIX: this plugin used to
        // resolve it here, at apply — but the permission plugin
        // publishes the gate AFTER the executor applies, so the lookup
        // always missed and every shipped boot ran ungated; the absent
        // case also fell back to an ungated executor). The plugin never
        // publishes an ungated executor: a boot that mounts no policy
        // refuses every call CLOSED.
        let service = ToolExecutorService::with_context_gate(
            Arc::clone(&registry_slot.registry),
            input.max_parallel,
            ctx.clone(),
        );
        // The operator's hooks ride the same publication: the plugin
        // normalized empty to `None` at construction, so a hook-less
        // boot publishes exactly the executor it always did.
        let service = match &input.hooks {
            Some(hooks) => service.with_hooks(hooks.clone()),
            None => service,
        };
        let service = Arc::new(service);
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
