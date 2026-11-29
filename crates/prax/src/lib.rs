//! prax — the composition root: one boot for the whole stack, shared by
//! the CLI binary, the TUI, and the scenario harness.
//!
//! # What this crate is
//!
//! - [`boot_stack`]: the single assembly point — every service
//!   constructed and published in one fail-closed step order, the
//!   post-boot tool mounting (builtin tools, skill, orchestration),
//!   and (when asked) the gateway HTTP listener
//! - [`BootStackBuilder`]: the same assembly with the override point
//!   rigs and embedders need (a caller-supplied model seam); `boot_stack`
//!   is its defaults
//! - [`StackConfig`]: what to boot — gateway on/off, policy posture,
//!   workspace and data dirs, port, gateway token
//! - [`PolicyConfig`]: the operator's policy knobs — the initial
//!   permission mode, `prax.toml` rule rows, the command-prefix
//!   allowlist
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

mod boot;
mod config;
mod policy;
mod summarizer;

pub use boot::{
    BootStackBuilder, BootedStack, PolicyConfig, SandboxConfig, StackConfig, Teardown, TrustSeam,
    boot_stack,
};
pub use config::{
    FileConfig, is_trusted, load_config, load_config_at, route, route_config, trust_store_path,
    trusted_from, workspace_trusted, write_trust,
};
pub use policy::{ModeComposition, WorkspaceTrust, boot_policy, switch_mode, trust_session};
pub use prax_contract as contract;
pub use prax_core as core;
