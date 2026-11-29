//! `prax::core` — the Host: the crate that assembles and supervises Cordis plugins.
//!
//! # What this crate is
//!
//! The generic boot transaction machine — validate, plan, execute, probe,
//! deliver, or roll back — holding nothing prax-specific; the real
//! composition root is the `prax` crate, which wires the shipped plugins.
//! The Host does not think: it
//! takes a **trusted profile** (which plugin provides which service), proves
//! the profile is sound, asks the Cordis loader to start every plugin,
//! verifies each required service actually became available, and — on any
//! problem — takes everything back down in reverse order. All real behavior
//! lives in plugin crates; the Host only admits, wires, and disposes them.
//!
//! # The boot transaction, in five steps
//!
//! 1. **Validate** ([`TrustedProfile::validate`]) — every selected service is
//!    a known name, every plugin key is registered, no service has two
//!    providers, every required service is covered. A bad profile never
//!    reaches the loader.
//! 2. **Plan** — selections become a `cordis-loader`
//!    [`LoadPlan`](cordis_loader::LoadPlan); spawn order follows selection
//!    order.
//! 3. **Execute** — the loader resolves each entry through the
//!    [`PluginRegistry`] (config is validated *inside* each plugin's own
//!    prepare step, never by the Host) and spawns its fiber.
//! 4. **Readiness** — every [`ReadinessProbe`](host::ReadinessProbe) must
//!    observe its service on the live context. A missing service is a failed
//!    boot, not a degraded one.
//! 5. **Rollback or deliver** — any failure disposes everything already
//!    spawned, in reverse spawn order, and reports the original error. A
//!    successful boot hands back a [`Host`](host::Host) whose
//!    [`shutdown`](host::Host::shutdown) tears down deterministically the
//!    same way.
//!
//! # Reading order
//!
//! 1. [`profile`] — what an operator is allowed to ask for
//! 2. [`resolver`] — the vetted plugin set and how config reaches a plugin
//! 3. [`host`] — the boot transaction itself
//! 4. [`error`] — every way the Host says "no"
//!
//! The data vocabulary the plugins speak lives in
//! [`prax_contract`] (re-exported as [`contract`]).
//!
//! # See it run
//!
//! ```text
//! cargo run -p prax-core --example boot_toy   # full boot → use → teardown tour
//! cargo test -p prax-core                     # Cordis lifecycle smoke test
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo fmt --check
//! cargo clippy --all-targets --all-features -- -D warnings
//! cargo test --workspace
//! cargo doc -p prax-core --no-deps --open
//! ```

pub mod error;
pub mod host;
pub mod profile;
pub mod resolver;

pub use prax_contract as contract;
pub use profile::{ProviderSelection, TrustedProfile};
pub use resolver::PluginRegistry;
