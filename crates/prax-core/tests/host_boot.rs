//! Host boot integration tests: profile validation, loader execution,
//! fail-closed rollback, readiness, and reverse-order teardown — against
//! the pinned `cordis-core`/`cordis-loader` graph (Cordis pin 0.6.1 evidence).

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use cordis_core::{Context, Plugin, Service};
use prax_core::contract::service::KNOWN_SERVICES;
use prax_core::error::HostError;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;

/// Failure while publishing a test service.
#[derive(Debug, thiserror::Error)]
#[error("provide failed: {0}")]
struct ProvideFailed(String);

/// Failure used by the plugin that always refuses to start.
#[derive(Debug, thiserror::Error)]
#[error("apply refused by test")]
struct Refused;

/// A service the clock plugin publishes; readiness probes resolve it.
#[derive(Debug)]
struct Clock;

impl Service for Clock {
    const NAME: &'static str = "test/clock";
}

#[derive(Debug, Clone)]
struct ClockPlugin;

struct ClockInput;

impl Plugin for ClockPlugin {
    type Config = ();
    type Input = ClockInput;
    type PrepareError = Infallible;
    type ApplyError = ProvideFailed;

    fn prepare(&self, (): ()) -> Result<ClockInput, Infallible> {
        Ok(ClockInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; this publisher only provides synchronously"
    )]
    async fn apply(&self, ctx: Context, _input: &ClockInput) -> Result<(), ProvideFailed> {
        let _seat = ctx
            .provide(Arc::new(Clock))
            .map_err(|error| ProvideFailed(error.to_string()))?;
        Ok(())
    }
}

/// A second publishable service, to exercise multi-plugin rosters.
#[derive(Debug)]
struct AuditTrail {
    entries: Mutex<Vec<&'static str>>,
}

impl Service for AuditTrail {
    const NAME: &'static str = "test/audit";
}

#[derive(Debug, Clone)]
struct AuditPlugin;

struct AuditInput {
    trail: Arc<AuditTrail>,
}

impl Plugin for AuditPlugin {
    type Config = ();
    type Input = AuditInput;
    type PrepareError = Infallible;
    type ApplyError = ProvideFailed;

    fn prepare(&self, (): ()) -> Result<AuditInput, Infallible> {
        Ok(AuditInput {
            trail: Arc::new(AuditTrail {
                entries: Mutex::new(Vec::new()),
            }),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; this publisher only provides synchronously"
    )]
    async fn apply(&self, ctx: Context, input: &AuditInput) -> Result<(), ProvideFailed> {
        let _trail = ctx
            .provide(Arc::clone(&input.trail))
            .map_err(|error| ProvideFailed(error.to_string()))?;
        Ok(())
    }
}

/// A plugin whose apply always fails, to exercise rollback.
#[derive(Debug, Clone)]
struct RefusedPlugin;

impl Plugin for RefusedPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Refused;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; this plugin refuses synchronously"
    )]
    async fn apply(&self, _ctx: Context, _input: &()) -> Result<(), Refused> {
        Err(Refused)
    }
}

fn registry() -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    registry.register_plugin("clock", ClockPlugin);
    registry.register_plugin("audit", AuditPlugin);
    registry.register_plugin("refused", RefusedPlugin);
    registry
}

fn test_services() -> Vec<&'static str> {
    let mut services = KNOWN_SERVICES.to_vec();
    services.extend_from_slice(&["test/clock", "test/audit"]);
    services
}

#[tokio::test]
async fn boots_checks_readiness_and_tears_down() {
    let ctx = Context::new();
    let profile = TrustedProfile {
        required: vec!["test/clock", "test/audit"],
        selections: vec![
            ProviderSelection::new("test/clock", "clock"),
            ProviderSelection::new("test/audit", "audit"),
        ],
    };
    let host = Host::boot(
        &ctx,
        &profile,
        &registry(),
        &test_services(),
        vec![
            ReadinessProbe::published::<Clock>("test/clock"),
            ReadinessProbe::published::<AuditTrail>("test/audit"),
        ],
    )
    .await
    .expect("valid profile boots");
    assert_eq!(host.roster().len(), 2, "both plugins must be on the roster");

    let audit = ctx
        .try_service::<AuditTrail>()
        .expect("audit service visible after boot");
    audit
        .entries
        .lock()
        .expect("audit lock poisoned")
        .push("booted");

    host.shutdown()
        .await
        .expect("reverse-order teardown succeeds");

    assert!(
        ctx.try_service::<Clock>().is_err(),
        "shutdown must withdraw service visibility"
    );
    assert!(
        ctx.try_service::<AuditTrail>().is_err(),
        "shutdown must withdraw every published service"
    );
}

#[tokio::test]
async fn duplicate_provider_for_one_service_is_rejected() {
    let profile = TrustedProfile {
        required: vec!["test/clock"],
        selections: vec![
            ProviderSelection::new("test/clock", "clock"),
            ProviderSelection::new("test/clock", "audit"),
        ],
    };
    let error = Host::boot(
        &Context::new(),
        &profile,
        &registry(),
        &test_services(),
        vec![],
    )
    .await
    .expect_err("two providers for one service must refuse");
    assert!(matches!(error, HostError::Profile { .. }), "got {error:?}");
}

#[tokio::test]
async fn unknown_plugin_key_fails_closed() {
    let profile = TrustedProfile {
        required: vec![],
        selections: vec![ProviderSelection::new("test/clock", "ghost")],
    };
    let error = Host::boot(
        &Context::new(),
        &profile,
        &registry(),
        &test_services(),
        vec![],
    )
    .await
    .expect_err("unvetted plugin key must refuse");
    assert!(
        matches!(error, HostError::UnknownPlugin { .. }),
        "got {error:?}"
    );
}

#[tokio::test]
async fn failed_spawn_rolls_back_already_spawned_fibers() {
    let ctx = Context::new();
    let profile = TrustedProfile {
        required: vec![],
        selections: vec![
            ProviderSelection::new("test/clock", "clock"),
            ProviderSelection::new("test/audit", "refused"),
        ],
    };
    let error = Host::boot(&ctx, &profile, &registry(), &test_services(), vec![])
        .await
        .expect_err("failing apply must abort the boot");
    assert!(matches!(error, HostError::Boot { .. }), "got {error:?}");
    assert!(
        ctx.try_service::<Clock>().is_err(),
        "rollback must withdraw services spawned before the failure"
    );
}

#[tokio::test]
async fn missing_readiness_signal_rolls_back() {
    let ctx = Context::new();
    let profile = TrustedProfile {
        required: vec![],
        selections: vec![ProviderSelection::new("test/clock", "clock")],
    };
    let error = Host::boot(
        &ctx,
        &profile,
        &registry(),
        &test_services(),
        vec![ReadinessProbe::published::<AuditTrail>("test/audit")],
    )
    .await
    .expect_err("unsatisfied probe must abort the boot");
    assert!(
        matches!(error, HostError::Readiness { .. }),
        "got {error:?}"
    );
    assert!(
        ctx.try_service::<Clock>().is_err(),
        "rollback must withdraw the spawned clock service"
    );
}
