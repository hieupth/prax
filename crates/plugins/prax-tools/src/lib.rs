//! prax-tools — the tool runtime: the registry tools register into and
//! the native executor that runs them. One crate because they are one
//! subsystem.
//!
//! # What this crate is
//!
//! - `registry`: `ToolRegistryService`, `ToolImpl`, snapshots,
//!   generation-frozen resolution
//! - `executor`: the bounded native executor with model-order settle
//! - `hooks`: the operator's pre/post dispatch shell hooks
//! - [`registry_plugin`] / [`executor_plugin`]: the Cordis plugin
//!   wrappers for the host profile
//!
//! The built-in tools (files/view/run/find/search) live in
//! `prax-builtin-tools`, the tool collection the assembler mounts on top
//! of this machinery.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tools
//! cargo clippy -p prax-tools --all-targets -- -D warnings
//! ```

pub mod executor;
pub mod executor_plugin;
pub mod hooks;
pub mod registry;
pub mod registry_plugin;

pub use executor::SettledCall;
pub use executor::ToolExecutorService;
pub use executor_plugin::ToolExecutorPlugin;
pub use hooks::Hooks;
pub use registry::{Registration, ResolvedTool, ToolDefinition, ToolImpl, ToolRegistryService};
pub use registry_plugin::ToolsPlugin;
