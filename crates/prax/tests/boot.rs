//! Boot-contract regression tests for the composition root: the
//! refused gateway+permissive pairing, the full readiness-probe set
//! (green on the real stack), and the gateway bind error path.

use std::path::{Path, PathBuf};

use prax::StackConfig;

fn boot_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-boot-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir boot dir");
    dir
}

/// The two bootable postures. The refused third pairing (gateway +
/// permissive) is written out literally in its own test.
#[derive(Clone, Copy)]
enum Posture {
    /// No listener; everything the stack ships is allowed.
    Headless,
    /// Listener + ask-decider; the human approves `builtin/run`.
    Serve,
}

fn config(dir: &Path, posture: Posture, port: u16) -> StackConfig {
    let (gateway, permissive) = match posture {
        Posture::Headless => (false, true),
        Posture::Serve => (true, false),
    };
    StackConfig {
        gateway,
        permissive,
        selector: false,
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port,
    }
}

#[tokio::test]
async fn gateway_permissive_pairing_is_refused() {
    // Regression: this posture used to boot green — a reachable
    // listener that auto-approves every `builtin/run`.
    let dir = boot_dir("pairing");
    let config = StackConfig {
        gateway: true,
        permissive: true,
        selector: false,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
    };
    let Err(error) = prax::boot_stack(&config).await else {
        panic!("gateway + permissive must refuse to boot");
    };
    assert!(error.contains("permissive"), "names the refusal: {error}");
}

#[tokio::test]
async fn headless_stack_boots_green_under_the_full_probe_set() {
    // Guards the expanded readiness probes: every probe must pass
    // against the REAL plugin set, or headless boots break.
    let dir = boot_dir("headless");
    let stack = prax::boot_stack(&config(&dir, Posture::Headless, 0))
        .await
        .expect("headless boot");
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn serve_stack_boots_green_and_binds_the_gateway() {
    let dir = boot_dir("serve");
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    assert!(stack.addr.is_some(), "bound address reported");
    assert!(stack.listener.is_some() && stack.app.is_some());
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn a_blocked_gateway_bind_fails_with_a_clear_error() {
    let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("squatter");
    let port = squatter.local_addr().expect("addr").port();
    let dir = boot_dir("blocked");
    let Err(error) = prax::boot_stack(&config(&dir, Posture::Serve, port)).await else {
        panic!("a blocked bind must fail the boot");
    };
    assert!(
        error.contains("cannot bind"),
        "the error names the bind failure: {error}"
    );
    drop(squatter);
}
