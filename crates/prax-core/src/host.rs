//! Host boot, readiness, and teardown (docs/core/prax.md §3–§5).

// ---------------------------------------------------------------------------
// GROUP — THE BOOT TRANSACTION
//
// Function: one fail-closed transaction that either delivers a fully
// working system (`Ok(Host)` with a live context and roster) or leaves
// nothing behind — plus the matching deterministic teardown.
//
// Situation: observed against boot_toy — a valid profile boots and the
// roster prints; a probe for a service nobody provides
// (`published::<Missing>("toy/missing")`) fails AFTER the plugin spawned:
// the error surfaces as `Error: Readiness { service: "toy/missing" }` and
// the already-spawned greeter is rolled back SILENTLY (the rollback's own
// errors are swallowed — the original cause is what the operator needs).
//
// Mechanism (five steps, in order):
// 1. VALIDATE — the profile's four rules; a violation returns Err with
//    nothing spawned.
// 2. PLAN — selections merge into a loader plan with ONE entry per
//    plugin (a plugin publishes every service of its selections in a
//    single apply; a second application would collide with itself).
// 3. EXECUTE — the loader resolves each entry through the registry,
//    spawns its fiber, and the plugin's apply publishes its services
//    onto the context.
// 4. READINESS — every probe must OBSERVE its service on the live
//    context (the same type-based lookup a consumer will use); a missing
//    service is a failed boot, never a degraded one.
// 5. DELIVER or ROLLBACK — any failure disposes already-spawned fibers
//    in reverse spawn order and reports the original error.
// `shutdown` is the same rollback on demand: reverse order, keep going
// past individual failures, report the first one.
// ---------------------------------------------------------------------------
//!
//! Boot is one fail-closed transaction: validate the profile, build a
//! `cordis-loader` plan, execute it, collect the delivered fiber handles in
//! spawn order, then prove every required service is actually visible. Any
//! failure rolls back — already-spawned fibers are disposed in reverse spawn
//! order — so a failed boot leaves no partial system behind.

use std::sync::Arc;

use cordis_core::{Context, FiberHandle, Service};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::plan::{LoadPlanBuilder, PlanError, PluginEntry};
use cordis_loader::resolver::PluginRequest;

use crate::error::HostError;
use crate::profile::TrustedProfile;
use crate::resolver::PluginRegistry;

/// One readiness requirement: after spawn, `probe` must observe the service
/// named `service` on the boot context.
pub struct ReadinessProbe {
    /// Service the probe watches for.
    pub service: &'static str,
    /// Returns `true` when the service is visible.
    pub probe: Arc<dyn Fn(&Context) -> bool + Send + Sync>,
}

impl ReadinessProbe {
    /// Probe that the service value of type `S` is published and visible.
    pub fn published<S: Service>(service: &'static str) -> Self {
        Self {
            service,
            probe: Arc::new(|ctx: &Context| ctx.try_service::<S>().is_ok()),
        }
    }
}

impl std::fmt::Debug for ReadinessProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadinessProbe")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

/// One composition-root teardown step: a synchronous closure
/// [`Host::shutdown`] runs BEFORE the fibers are disposed. It exists for
/// resources that fiber disposal cannot free — a service pinned past
/// disposal by a runtime-lifetime registration can still release its
/// OS resources (a cross-process write lease, a spawned child) here, at
/// the one point every stack teardown is guaranteed to pass through.
pub type TeardownStep = std::sync::Arc<dyn Fn() + Send + Sync>;

/// A booted host: the live context plus the delivered fiber handles, in
/// spawn order. Dropping a `Host` does not tear it down — call
/// [`shutdown`](Host::shutdown) for deterministic reverse-order disposal.
#[derive(Clone)]
pub struct Host {
    ctx: Context,
    roster: Vec<(String, FiberHandle)>,
    /// Composition-root teardown steps (see [`TeardownStep`]); attached
    /// by the boot after `Host::boot` returns.
    teardown: Option<TeardownStep>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("roster", &self.roster)
            .field("teardown", &self.teardown.is_some())
            .finish_non_exhaustive()
    }
}

impl Host {
    /// Boot the profile against the registry, fail-closed at every step.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Profile`] / [`HostError::UnknownPlugin`] for an
    /// invalid profile, [`HostError::Boot`] when an entry fails to spawn,
    /// or [`HostError::Readiness`] when a probe stays unsatisfied — in every
    /// failure case already-spawned fibers are disposed first.
    pub async fn boot(
        ctx: &Context,
        profile: &TrustedProfile,
        registry: &PluginRegistry,
        known_services: &[&str],
        readiness: Vec<ReadinessProbe>,
    ) -> Result<Self, HostError> {
        profile.validate(known_services, registry)?;

        let mut builder = LoadPlanBuilder::new();
        let mut ids = Vec::with_capacity(profile.selections.len());
        // ONE plan entry per PLUGIN, not per selection: a plugin publishes
        // every service its selections name in a single apply (the llm
        // plugin publishes `prax/llm` AND `prax/model-client` in one
        // spawn). A second application of the same key would collide with
        // its own first publication — "already has a publication" — and
        // the profile would kill the boot it describes.
        let mut entry_by_plugin = std::collections::HashMap::<&str, _>::new();
        for selection in &profile.selections {
            if entry_by_plugin.contains_key(selection.plugin) {
                // One plan entry per plugin; this later selection only
                // names another service the same apply publishes.
                continue;
            }
            let mut entry = PluginEntry::new(selection.config.clone());
            entry.key = Some(selection.plugin.to_owned());
            let id = builder
                .add_plugin(None, entry)
                .map_err(|error: PlanError| HostError::Profile {
                    detail: error.to_string(),
                })?;
            entry_by_plugin.insert(selection.plugin, id.clone());
            ids.push((selection.plugin.to_owned(), id));
        }
        let plan = builder
            .finish()
            .map_err(|error: PlanError| HostError::Profile {
                detail: error.to_string(),
            })?;

        let outcome = plan
            .load(ctx, &|request: PluginRequest<'_>| registry.resolve(request))
            .await;

        let mut roster = Vec::with_capacity(ids.len());
        for (resolve_key, id) in ids {
            match outcome.entry(&id) {
                Some(EntryOutcome::Spawned { fiber_handle, .. }) => {
                    roster.push((resolve_key, fiber_handle.clone()));
                }
                Some(
                    EntryOutcome::Disabled { .. }
                    | EntryOutcome::Pruned { .. }
                    | EntryOutcome::Group { .. },
                ) => {}
                Some(EntryOutcome::Failed { failure, .. }) => {
                    // Secondary: the primary boot error is returned; rollback failures are
                    // surfaced only when rollback is the operation itself.
                    let _ = rollback(&roster).await;
                    return Err(HostError::Boot {
                        resolve_key,
                        diagnostic: failure.to_string(),
                    });
                }
                Some(unknown) => {
                    // Secondary: the primary boot error is returned; rollback failures are
                    // surfaced only when rollback is the operation itself.
                    let _ = rollback(&roster).await;
                    return Err(HostError::Boot {
                        resolve_key,
                        diagnostic: format!("unsupported loader outcome row: {unknown:?}"),
                    });
                }
                None => {
                    // Secondary: the primary boot error is returned; rollback failures are
                    // surfaced only when rollback is the operation itself.
                    let _ = rollback(&roster).await;
                    return Err(HostError::Boot {
                        resolve_key,
                        diagnostic: "no outcome row for a plan entry".to_owned(),
                    });
                }
            }
        }

        for probe in &readiness {
            if !(probe.probe)(ctx) {
                // Secondary: the primary boot error is returned; rollback failures are
                // surfaced only when rollback is the operation itself.
                let _ = rollback(&roster).await;
                return Err(HostError::Readiness {
                    service: probe.service,
                });
            }
        }

        Ok(Self {
            ctx: ctx.clone(),
            roster,
            teardown: None,
        })
    }

    /// The live boot context.
    pub fn context(&self) -> &Context {
        &self.ctx
    }

    /// Attach one composition-root teardown step (see [`TeardownStep`]).
    /// `shutdown()` runs it before disposing the fibers.
    #[must_use]
    pub fn with_teardown(mut self, step: TeardownStep) -> Self {
        self.teardown = Some(step);
        self
    }

    /// Resolve-key/handle pairs in spawn order.
    pub fn roster(&self) -> &[(String, FiberHandle)] {
        &self.roster
    }

    /// Tear down deterministically: dispose fibers in reverse spawn order
    /// (docs/core/prax.md §5). All fibers are disposed even if one fails;
    /// the first failure is returned afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Teardown`] naming the first entry whose disposal
    /// failed.
    pub async fn shutdown(self) -> Result<(), HostError> {
        // Composition-root teardown runs FIRST: a step releases OS
        // resources the fiber disposal below cannot reach (services
        // pinned past disposal by runtime-lifetime registrations).
        if let Some(step) = &self.teardown {
            step();
        }
        rollback(&self.roster).await
    }
}

/// Dispose `roster` in reverse spawn order; keep going past individual
/// failures and report the first one.
async fn rollback(roster: &[(String, FiberHandle)]) -> Result<(), HostError> {
    let mut first_failure = None;
    for (resolve_key, handle) in roster.iter().rev() {
        if let Err(error) = handle.dispose().await
            && first_failure.is_none()
        {
            first_failure = Some(HostError::Teardown {
                resolve_key: resolve_key.clone(),
                diagnostic: error.to_string(),
            });
        }
    }
    match first_failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
