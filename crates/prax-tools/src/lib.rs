//! prax-tools — the tool runtime: the registry tools register into,
//! the native executor that runs them, and the built-in file tools.
//! One crate because they are one subsystem.
//!
//! # What this crate is
//!
//! - `registry`: `ToolRegistryService`, `ToolImpl`, snapshots,
//!   generation-frozen resolution
//! - `executor`: the bounded native executor with model-order settle
//! - `files`: `tool-files/*` read/write/edit tools over a workspace
//!   root
//! - [`registry_plugin`] / [`executor_plugin`] / [`files_plugin`]: the
//!   Cordis plugin wrappers for the host profile
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tools
//! cargo clippy -p prax-tools --all-targets -- -D warnings
//! ```

pub mod executor;
pub mod executor_plugin;
pub mod files;
pub mod files_plugin;
pub mod registry;
pub mod registry_plugin;

pub use executor::SettledCall;
pub use executor::ToolExecutorService;
pub use executor_plugin::ToolExecutorPlugin;
pub use files::WorkspaceRoot;
pub use files::register_all;
pub use files_plugin::ToolFilesPlugin;
pub use registry::{Registration, ResolvedTool, ToolDefinition, ToolImpl, ToolRegistryService};
pub use registry_plugin::ToolsPlugin;
