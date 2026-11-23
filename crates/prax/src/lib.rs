//! prax — the composition root: one boot for the whole stack, shared by
//! the CLI binary, the TUI, and the scenario harness.
//!
//! # What this crate is
//!
//! - [`boot_stack`]: the single assembly point — plugin registry, trusted
//!   profile, readiness probes, post-boot tool mounting (builtin tools,
//!   skill, orchestration), and (when asked) the gateway HTTP listener
//! - [`BootStackBuilder`]: the same assembly with the two override
//!   points rigs and embedders need (a caller-supplied model seam, a
//!   single-plugin swap); `boot_stack` is its defaults
//! - [`StackConfig`]: what to boot — gateway on/off, policy posture,
//!   selector on/off, workspace and data dirs, port
//! - [`load_config`]: `prax.toml` + environment overrides
//! - the crate is also the facade: `prax::core` and `prax::contract`
//!
//! # How to check this crate
//!
//! ```text
//! cargo run -p prax            # serve mode: full stack + gateway
//! cargo run -p prax -- --turn "…"   # one headless turn, no gateway
//! cargo test --workspace
//! ```

use std::path::Path;

mod boot;
mod config;
mod policy;
mod summarizer;

pub use boot::{BootStackBuilder, BootedStack, StackConfig, boot_stack};
pub use config::{FileConfig, load_config, route, route_config};
pub use prax_contract as contract;
pub use prax_core as core;

/// Path helper for consumers building scenarios/TUIs: ensure a dir
/// exists before the stack writes into it.
///
/// # Errors
///
/// The underlying io error.
pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}
