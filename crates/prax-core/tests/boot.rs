//! Boot smoke test: the pinned Cordis graph performs the complete lifecycle
//! transaction the Host will own — prepare, seal, spawn, observe, dispose —
//! and generation-owned cleanup retires registrations with the fiber
//! (Cordis pin evidence; run with `cargo test -p prax`).

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use cordis_core::event::{ListenerRegistrationError, observer_sync};
use cordis_core::{Context, Event, Plugin, PreparedPlugin, Routing};

struct BootPing;

impl Event for BootPing {
    const NAME: &'static str = "prax/host.boot";
    type Args = String;
    type Output = ();
}

#[derive(Debug)]
struct BootObserver {
    seen: Arc<Mutex<Vec<String>>>,
}

struct BootInput {
    seen: Arc<Mutex<Vec<String>>>,
}

impl Plugin for BootObserver {
    type Config = ();
    type Input = BootInput;
    type PrepareError = Infallible;
    type ApplyError = ListenerRegistrationError;

    fn prepare(&self, (): ()) -> Result<BootInput, Infallible> {
        Ok(BootInput {
            seen: Arc::clone(&self.seen),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; this observer only registers synchronously"
    )]
    async fn apply(&self, ctx: Context, input: &BootInput) -> Result<(), Self::ApplyError> {
        let seen = Arc::clone(&input.seen);
        ctx.on::<BootPing, _>(observer_sync(move |_, name: String| {
            seen.lock().expect("observation lock poisoned").push(name);
            Ok::<_, Infallible>(())
        }))?;
        Ok(())
    }
}

#[tokio::test]
async fn boots_spawns_observes_and_disposes() {
    let ctx = Context::new();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let plugin = BootObserver {
        seen: Arc::clone(&seen),
    };
    let input = plugin.prepare(()).expect("unit config always prepares");
    let sealed = PreparedPlugin::from_input(plugin, input);
    let handle = ctx
        .spawn(sealed)
        .await
        .expect("spawn performs the lifecycle transaction");

    ctx.emit::<BootPing>(Routing::Unscoped, "boot".to_owned())
        .await
        .expect("typed dispatch to a live listener");
    assert_eq!(
        seen.lock().expect("observation lock poisoned").as_slice(),
        ["boot"],
        "listener must observe the emitted event"
    );

    handle
        .dispose()
        .await
        .expect("consumer-owned teardown disposes the fiber");
    ctx.emit::<BootPing>(Routing::Unscoped, "after-teardown".to_owned())
        .await
        .expect("emit after teardown is allowed; nobody listens");
    assert_eq!(
        seen.lock().expect("observation lock poisoned").as_slice(),
        ["boot"],
        "generation-owned cleanup must retire the listener with the fiber"
    );
}
