//! prax-tools — the shared tool seam: registry, snapshots, guarded
//! resolution.
//!
//! # What this crate is
//!
//! The tool registry plugin: providers register tool schemas and
//! implementations under namespaced names; each model step freezes what it
//! saw into a [`ToolSnapshot`](prax_contract::tool::ToolSnapshot); dispatch
//! resolves *only* through a live
//! snapshot generation. The registry never executes anything itself —
//! scheduling and settlement belong to the executor plugin, which keeps
//! this seam free of cycles.
//!
//! Guarantees, in one breath:
//!
//! - **one name, one implementation**: registering an existing name is
//!   refused until the old registration retires;
//! - **snapshots are frozen**: a generation number stamps every snapshot;
//!   a registration change after the freeze bumps the generation, and
//!   resolving against the old one fails with `StaleGeneration` instead
//!   of dispatching something the model never saw;
//! - **retire is the only removal**: a retire token drops exactly the
//!   registration that produced it.
//!
//! # Reading order
//!
//! 1. `registry` — `ToolDefinition`, `ToolImpl`, `ToolRegistryService`
//! 2. this module — `ToolsPlugin`: the Cordis wiring
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::session::SessionId;
//! use prax_contract::tool::{Generation, NamespacedName, ToolCallId, ToolOutcome, ToolSnapshot};
//! use prax_tools::registry::{ToolDefinition, ToolImpl, ToolRegistryService};
//! use std::sync::Arc;
//!
//! struct Echo;
//! impl ToolImpl for Echo {
//!     fn definition(&self) -> ToolDefinition {
//!         ToolDefinition::new(
//!             NamespacedName { namespace: "test".into(), name: "echo".into() },
//!             "Echoes its input",
//!             serde_json::json!({ "type": "object" }),
//!         )
//!     }
//!     fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
//!         ToolOutcome::Succeeded {
//!             value: arguments,
//!             content: vec![prax_contract::llm::ContentBlock::Text {
//!                 text: "echoed".into(),
//!             }],
//!             provenance: prax_contract::tool::Provenance {
//!                 provider: "test".into(),
//!                 operation: None,
//!                 policy: None,
//!             },
//!         }
//!     }
//! }
//!
//! let registry = ToolRegistryService::new();
//! let token = registry.register(Arc::new(Echo)).expect("first registration wins");
//! let snapshot = registry.snapshot();
//! assert_eq!(snapshot.schemas.len(), 1);
//!
//! let resolved = registry.resolve(&snapshot, "test/echo").expect("live generation resolves");
//! assert!(resolved.definition.name.to_string().starts_with("test/"));
//!
//! registry.retire(&token);
//! assert!(registry.snapshot().schemas.is_empty(), "retire removes exactly its registration");
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tools
//! cargo clippy -p prax-tools --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::service::ToolRegistry as ToolRegistryName;

use crate::registry::ToolRegistryService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tools plugin failed: {0}")]
pub struct ToolsPluginError(pub String);

/// Cordis plugin publishing the registry as the `prax/tool-registry`
/// service. Tool providers resolve it at apply time and register into it.
#[derive(Debug, Clone, Default)]
pub struct ToolsPlugin;

/// Prepared input: an empty registry, sealed before admission.
#[derive(Debug, Default)]
pub struct ToolsInput {
    registry: Arc<ToolRegistryService>,
}

impl Plugin for ToolsPlugin {
    type Config = ();
    type Input = ToolsInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolsPluginError;

    fn prepare(&self, (): ()) -> Result<ToolsInput, std::convert::Infallible> {
        Ok(ToolsInput {
            registry: Arc::new(ToolRegistryService::new()),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ToolsInput) -> Result<(), Self::ApplyError> {
        // The CONTRACT slot goes into the rendezvous (`prax/tool-registry`):
        // consumers resolve `prax_contract::tool::ToolRegistrySlot` and see
        // only the trait — never this crate's concrete registry type.
        // Move-and-coerce: `Arc::clone` would infer T before the
        // unsizing coercion and fail to typecheck.
        let registry = Arc::clone(&input.registry);
        let registry: Arc<dyn prax_contract::tool::ToolRegistry> = registry;
        let _publication = ctx
            .provide(Arc::new(prax_contract::tool::ToolRegistrySlot { registry }))
            .map_err(|error| ToolsPluginError(error.to_string()))?;
        Ok(())
    }
}

// Keep the service NAME linked to the contract catalogue.
const _: () = {
    let _ = <ToolRegistryName as cordis_core::Service>::NAME;
};
