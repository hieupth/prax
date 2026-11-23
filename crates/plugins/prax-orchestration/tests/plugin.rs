//! The orchestration plugin: both delegation tools register through
//! the lifecycle, and every missing or refusing dependency fails the
//! apply closed.

use std::convert::Infallible;
use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::orchestration::{ChildTurnReport, ChildTurnRunner};
use prax_contract::session::SessionId;
use prax_contract::tool::{
    NamespacedName, ToolDefinition, ToolImpl, ToolOutcome, ToolRegistrySlot,
};
use prax_core::error::HostError;
use prax_core::host::Host;
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;
use prax_orchestration::OrchestrationPlugin;
use prax_sessions::SessionPlugin;
use prax_sessions::core::{InMemorySink, SessionCore};
use prax_tools::registry::ToolRegistryService;

/// A scripted child-turn seam: the plugin never calls it during
/// registration, it only needs the trait object to exist.
struct ScriptedRunner;

impl ChildTurnRunner for ScriptedRunner {
    fn run_child_turn(
        &self,
        _agent: prax_contract::session::AgentId,
        _session: &SessionId,
        _task: &str,
    ) -> Result<ChildTurnReport, String> {
        Ok(ChildTurnReport {
            final_text: "scripted".to_owned(),
            hit_step_limit: false,
        })
    }
}

/// A context carrying exactly what a healthy boot publishes before the
/// orchestration plugin applies: the registry slot and the session
/// store.
fn healthy_ctx() -> Context {
    let ctx = Context::new();
    let registry: Arc<dyn prax_contract::tool::ToolRegistry> = Arc::new(ToolRegistryService::new());
    let _registry_seat = ctx.provide(Arc::new(ToolRegistrySlot { registry }));
    let _session_seat = ctx.provide(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    ctx
}

#[tokio::test]
async fn orchestration_plugin_apply_registers_task_and_workflow() {
    let ctx = healthy_ctx();
    let plugin = OrchestrationPlugin::new(Arc::new(ScriptedRunner));
    let input = plugin
        .prepare(())
        .expect("orchestration prepare is infallible");
    plugin
        .apply(ctx.clone(), &input)
        .await
        .expect("apply registers both delegation tools");

    let slot = ctx
        .try_service::<ToolRegistrySlot>()
        .expect("registry slot resolves after apply");
    let names: Vec<String> = slot
        .registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"tool-subagent/task".to_owned()),
        "the registry snapshot advertises `task`: {names:?}"
    );
    assert!(
        names.contains(&"tool-workflow/workflow".to_owned()),
        "the registry snapshot advertises `workflow`: {names:?}"
    );
}

#[tokio::test]
async fn a_missing_registry_slot_fails_the_apply() {
    // No `prax/tool-registry` published: the delegation tools have
    // nowhere to register, so the plugin must refuse instead of
    // mounting into nothing.
    let ctx = Context::new();
    let _session_seat = ctx.provide(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    let plugin = OrchestrationPlugin::new(Arc::new(ScriptedRunner));
    let input = plugin
        .prepare(())
        .expect("orchestration prepare is infallible");
    let error = plugin
        .apply(ctx, &input)
        .await
        .expect_err("a missing registry slot must fail the apply");
    assert!(
        error.to_string().contains("tool registry"),
        "the error names the missing dependency: {error}"
    );
}

/// Holds the `tool-subagent/task` name so the plugin's first
/// registration is refused.
struct Squatter;

impl ToolImpl for Squatter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "tool-subagent".to_owned(),
                name: "task".to_owned(),
            },
            "squatter",
            serde_json::json!({ "type": "object" }),
        )
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        unreachable!("the squatter is never invoked")
    }
}

#[tokio::test]
async fn a_refusing_registry_fails_the_apply() {
    // A squatter already holds `tool-subagent/task`; the registry
    // refuses the first registration and the apply must fail closed —
    // the workflow tool never mounts behind a half-mounted task tool.
    let ctx = Context::new();
    let registry = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(Squatter))
        .expect("the squatter takes the name first");
    let registry_trait: Arc<dyn prax_contract::tool::ToolRegistry> = registry;
    let _registry_seat = ctx.provide(Arc::new(ToolRegistrySlot {
        registry: registry_trait,
    }));
    let _session_seat = ctx.provide(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));

    let plugin = OrchestrationPlugin::new(Arc::new(ScriptedRunner));
    let input = plugin
        .prepare(())
        .expect("orchestration prepare is infallible");
    let error = plugin
        .apply(ctx.clone(), &input)
        .await
        .expect_err("a refusing registry must fail the apply");
    assert!(
        error.to_string().contains("orchestration plugin failed"),
        "the registration conflict surfaces as a plugin error: {error}"
    );
    let slot = ctx
        .try_service::<ToolRegistrySlot>()
        .expect("slot resolves");
    let names: Vec<String> = slot
        .registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        !names.contains(&"tool-workflow/workflow".to_owned()),
        "the workflow tool must not mount behind the refusal: {names:?}"
    );
}

/// The wired step under test: the real plugin applied inside the host
/// transaction. The rig publishes no registry slot, so the apply
/// refuses — the transaction must abort and roll the host back.
#[derive(Clone)]
struct MountProbe;

impl Plugin for MountProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = prax_orchestration::OrchestrationPluginError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(
        &self,
        ctx: Context,
        _input: &(),
    ) -> Result<(), prax_orchestration::OrchestrationPluginError> {
        let plugin = OrchestrationPlugin::new(Arc::new(ScriptedRunner));
        let input = plugin
            .prepare(())
            .expect("orchestration prepare is infallible");
        plugin.apply(ctx, &input).await
    }
}

#[tokio::test]
async fn a_failing_apply_shuts_the_host_down() {
    // Mirrors the post-boot transaction tests: the session store spawns
    // first, then the orchestration apply fails (no registry slot in
    // this rig) — the boot must return Err and the rollback must
    // withdraw the session store, so no half-booted stack leaks.
    let ctx = Context::new();
    let mut registry = PluginRegistry::new();
    registry.register_plugin("session", SessionPlugin::volatile());
    registry.register_plugin("orchestration-mount", MountProbe);
    let profile = TrustedProfile {
        required: vec!["prax/session-store"],
        selections: vec![
            ProviderSelection::new("prax/session-store", "session"),
            ProviderSelection::new("prax/tool-registry", "orchestration-mount"),
        ],
    };
    let error = Host::boot(
        &ctx,
        &profile,
        &registry,
        prax_core::contract::service::KNOWN_SERVICES,
        vec![],
    )
    .await
    .expect_err("a failing orchestration apply must abort the boot");
    assert!(
        matches!(error, HostError::Boot { .. }),
        "the plugin error surfaces as a boot failure: {error:?}"
    );
    assert!(
        ctx.try_service::<SessionCore>().is_err(),
        "rollback withdraws the session store — the host was shut down"
    );
}

/// A service claiming the CONTRACT manager name, for the probe below.
struct SquattingSlot;

impl cordis_core::Service for SquattingSlot {
    const NAME: &'static str =
        <prax_contract::service::SubagentManager as cordis_core::Service>::NAME;
}

/// `prax/subagent-manager` has exactly ONE publisher. The crate once
/// shipped two: the seam module carried its own plugin and service
/// struct (a second manager instance), so the dead instance satisfied
/// resolutions by apply order and its doc claims were false. The
/// publication lives only in `plugin`; the seam module carries the
/// `ChildExecutor` trait alone.
#[test]
fn boot_publishes_exactly_one_subagent_manager() {
    let seam = include_str!("../src/subagents.rs");
    assert!(
        !seam.contains("impl Plugin for"),
        "the seam module must not publish services: it carries only the ChildExecutor trait"
    );
    assert!(
        !seam.contains("cordis_core::Service for"),
        "the seam module must not claim the prax/subagent-manager slot"
    );
    let plugin_source = include_str!("../src/plugin.rs");
    assert!(
        plugin_source.contains("SubagentManagerSlot"),
        "the orchestration plugin is the one publisher of the manager slot"
    );
}

/// And the booted context holds exactly one publication on the slot:
/// it resolves after apply, and a second claimant on the contract name
/// refuses.
#[tokio::test]
async fn the_manager_slot_admits_exactly_one_publication() {
    let ctx = healthy_ctx();
    let plugin = OrchestrationPlugin::new(Arc::new(ScriptedRunner));
    let input = plugin
        .prepare(())
        .expect("orchestration prepare is infallible");
    plugin
        .apply(ctx.clone(), &input)
        .await
        .expect("apply publishes the manager slot");
    assert!(
        ctx.try_service::<prax_contract::orchestration::SubagentManagerSlot>()
            .is_ok(),
        "the slot resolves after apply"
    );
    let squat = ctx
        .provide(Arc::new(SquattingSlot))
        .map(|_| ())
        .map_err(|error| error.to_string());
    assert!(
        squat.is_err(),
        "a second claimant on prax/subagent-manager refuses: {squat:?}"
    );
}
