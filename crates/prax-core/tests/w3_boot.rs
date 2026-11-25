//! The W1–W3 composition fixture: every plugin built so far boots through
//! the real host transaction, resolves its dependencies at apply time,
//! publishes its service, and tears down in reverse. This is the
//! compile-and-object-safety proof for the typed service wiring (values
//! are held as `Arc<T>` and resolved by concrete type across crates).

use std::sync::Arc;

use cordis_core::Context;
use prax_agent_registry::AgentRegistryPlugin;
use prax_approval::ApprovalPlugin;
use prax_approval::approval::ApprovalService;
use prax_contract::approval::ApprovalLedgerSlot;
use prax_contract::ledger::EffectLedgerSlot;
use prax_contract::prompt::SystemPromptSlot;
use prax_contract::session::{AgentRegistrySlot, SessionStoreSlot};
use prax_core::contract::service::KNOWN_SERVICES;
use prax_core::error::HostError;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;
use prax_sessions::SessionPlugin;
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::checkpoint_plugin::CheckpointPolicyPlugin;
use prax_sessions::core::EventSink;
use prax_system_prompt::SystemPromptPlugin;

fn registry_with_w3_plugins() -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    registry.register_plugin("session", SessionPlugin::volatile());
    registry.register_plugin("system-prompt", SystemPromptPlugin::default());
    registry.register_plugin("approval", ApprovalPlugin);
    registry.register_plugin("checkpoint-policy", CheckpointPolicyPlugin);
    registry.register_plugin("agent-registry", AgentRegistryPlugin);
    registry
}

#[tokio::test]
async fn w1_to_w3_plugins_boot_and_resolve_each_other() {
    let ctx = Context::new();
    let profile = TrustedProfile {
        required: vec![
            "prax/session-store",
            "prax/system-prompt",
            "prax/approval",
            "prax/checkpoint-policy",
            "prax/agent-registry",
        ],
        selections: vec![
            ProviderSelection::new("prax/session-store", "session"),
            ProviderSelection::new("prax/system-prompt", "system-prompt"),
            ProviderSelection::new("prax/approval", "approval"),
            ProviderSelection::new("prax/checkpoint-policy", "checkpoint-policy"),
            ProviderSelection::new("prax/agent-registry", "agent-registry"),
        ],
    };
    let host = Host::boot(
        &ctx,
        &profile,
        &registry_with_w3_plugins(),
        KNOWN_SERVICES,
        vec![
            ReadinessProbe::published::<SessionStoreSlot>("prax/session-store"),
            ReadinessProbe::published::<SystemPromptSlot>("prax/system-prompt"),
            // The CONSUMED SEAM each plugin publishes (the concrete
            // engine is deliberately not a publication — the asking
            // tool resolves only the trait slot; the boot's own
            // `readiness()` probes the same seams).
            ReadinessProbe::published::<ApprovalLedgerSlot>("prax/approval"),
            ReadinessProbe::published::<EffectLedgerSlot>("prax/checkpoint-policy"),
            ReadinessProbe::published::<AgentRegistrySlot>("prax/agent-registry"),
        ],
    )
    .await
    .expect("the W1-W3 composition boots");
    assert_eq!(host.roster().len(), 5);

    // Cross-crate service consumption, exactly how plugins do it:
    // the agent registry creates an agent through the session store,
    // and the store's own seam opens the fresh log (the registry trait
    // carries no session accessor — `SessionStore::open` is the shipped
    // write path).
    let registry = ctx
        .try_service::<AgentRegistrySlot>()
        .expect("registry published");
    let agent = registry
        .registry
        .create(
            prax_contract::auth::PrincipalId("fixture".to_owned()),
            prax_sessions::core::now_millis(),
        )
        .expect("agent creation runs through the booted session store");
    let store = ctx
        .try_service::<SessionStoreSlot>()
        .expect("store published");
    let session = store
        .store
        .open(&agent.session)
        .expect("the session store opens the agent's log");
    assert_eq!(session.events(None).len(), 0, "fresh log");

    host.shutdown().await.expect("reverse-order teardown");
    assert!(
        ctx.try_service::<SessionStoreSlot>().is_err(),
        "teardown withdraws services"
    );
}

#[tokio::test]
async fn approval_without_session_fails_closed() {
    let ctx = Context::new();
    // Approval needs the session service; spawning it alone must refuse.
    let mut registry = PluginRegistry::new();
    registry.register_plugin("approval", ApprovalPlugin);
    let profile = TrustedProfile {
        required: vec!["prax/approval"],
        selections: vec![ProviderSelection::new("prax/approval", "approval")],
    };
    let error = Host::boot(&ctx, &profile, &registry, KNOWN_SERVICES, vec![])
        .await
        .expect_err("missing dependency must fail closed");
    assert!(matches!(error, HostError::Boot { .. }), "got {error:?}");
}

// The session service value is shared as Arc<dyn> nowhere and as Arc<T>
// everywhere: keep the static assertion that the shared types stay Send
// + Sync (they cross await points in every consumer).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Arc<dyn EventSink>>();
    assert_send_sync::<SessionStoreSlot>();
    assert_send_sync::<ApprovalService>();
    assert_send_sync::<CheckpointPolicyService>();
    assert_send_sync::<AgentRegistrySlot>();
    assert_send_sync::<SystemPromptSlot>();
};
