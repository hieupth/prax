//! A complete Host tour in one runnable file: register a toy plugin, boot it
//! through a trusted profile, prove its service is ready, use it, and tear
//! everything down deterministically.
//!
//! Run with: `cargo run -p prax-core --example boot_toy`
//!
//! Every numbered comment maps to a step of the Host contract — read top to
//! bottom and you have read the whole crate.

// Examples are the crate's face to a human; progress lines are the point.
#![expect(clippy::print_stdout, reason = "this example prints on purpose")]

use std::convert::Infallible;
use std::sync::Arc;

use cordis_core::{Context, Plugin, Service};
use prax_core::contract::service::KNOWN_SERVICES;
use prax_core::error::HostError;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;

/// Failure while publishing the toy service.
#[derive(Debug, thiserror::Error)]
#[error("provide failed: {0}")]
struct ProvideFailed(String);

/// The toy service: one plugin publishes it, readiness resolves it by type.
/// It carries a little state to show services may be stateful (shared via
/// `Arc`, so interior mutability must be thread-safe).
struct Greeter {
    greeted: std::sync::atomic::AtomicUsize,
}

impl Service for Greeter {
    const NAME: &'static str = "toy/greeter";
}

impl Greeter {
    fn greet(&self, who: &str) -> String {
        self.greeted
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("hello, {who}")
    }
}

/// The toy plugin: Cordis calls `prepare` (validate config) before the
/// system exists, then `apply` (register behavior) once the fiber is live.
#[derive(Debug, Clone)]
struct GreeterPlugin;

struct GreeterInput;

impl Plugin for GreeterPlugin {
    type Config = (); // unit config: JSON `null`
    type Input = GreeterInput;
    type PrepareError = Infallible;
    type ApplyError = ProvideFailed;

    fn prepare(&self, (): ()) -> Result<GreeterInput, Infallible> {
        Ok(GreeterInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; this publisher only provides synchronously"
    )]
    async fn apply(&self, ctx: Context, _input: &GreeterInput) -> Result<(), ProvideFailed> {
        // Publishing makes the service visible under `"toy/greeter"` in this
        // context's realm — that is the whole plugin-side ceremony.
        let _seat = ctx
            .provide(Arc::new(Greeter {
                greeted: std::sync::atomic::AtomicUsize::new(0),
            }))
            .map_err(|error| ProvideFailed(error.to_string()))?;
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), HostError> {
    // (registry) Only linked-in, operator-vetted code may enter here.
    let mut registry = PluginRegistry::new();
    registry.register_plugin("greeter", GreeterPlugin);

    // (profile) The operator's wish, as data: plugin `greeter` must provide
    // service `toy/greeter`, and the boot requires it.
    let profile = TrustedProfile {
        required: vec!["toy/greeter"],
        selections: vec![ProviderSelection::new("toy/greeter", "greeter")],
    };

    // The catalogue this profile may draw from: the 19 core services plus
    // our toy entry.
    let mut known = KNOWN_SERVICES.to_vec();
    known.push("toy/greeter");

    // (boot) Steps 1–5 in one call: validate → plan → execute → readiness →
    // deliver. Any failure rolls everything back and returns the reason.
    let ctx = Context::new();
    let host = Host::boot(
        &ctx,
        &profile,
        &registry,
        &known,
        vec![ReadinessProbe::published::<Greeter>("toy/greeter")],
    )
    .await?;
    println!("boot ok: roster = {:?}", host.roster());

    // (use) With the system proven ready, consumers resolve services by
    // type — the same check the readiness probe used.
    let greeter = ctx
        .try_service::<Greeter>()
        .expect("readiness proved this exists");
    println!("greeter says: {}", greeter.greet("world"));
    println!(
        "greeter state: greeted {} caller(s)",
        greeter.greeted.load(std::sync::atomic::Ordering::Relaxed)
    );

    // (teardown) Deterministic, reverse spawn order; afterwards the service
    // is withdrawn and a fresh boot on the same context starts clean.
    host.shutdown().await?;
    match ctx.try_service::<Greeter>() {
        Ok(_) => {
            return Err(HostError::Readiness {
                service: "toy/greeter",
            });
        }
        Err(_) => println!("teardown ok: service withdrawn"),
    }
    Ok(())
}
