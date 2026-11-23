//! prax-orchestration — delegation and declarative workflows: the
//! subagent manager, child execution, the task and workflow TOOLS, the
//! workflow run ledger, DAG validation, and the wave engine. One crate
//! because they are one subsystem; the modules keep their boundaries.
//!
//! # What this crate is
//!
//! - `manager`: subagent lifecycles, budgets, activations
//! - `subagents`: the `ChildExecutor` seam hosts implement
//! - `in_process`: the executor that runs children on the shared
//!   driver's blocking bridge
//! - `task_tool`: the `tool-subagent/task` tool the model calls
//! - `run` / `dag`: the workflow run ledger and spec validation
//! - `workflow_tool`: the `tool-workflow/workflow` tool
//! - `engine`: the bounded wave engine that executes a DAG
//! - `plugin`: the Cordis plugin registering both delegation tools
//!   through the lifecycle
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-orchestration
//! cargo clippy -p prax-orchestration --all-targets -- -D warnings
//! ```

pub mod dag;
pub mod engine;
pub mod in_process;
pub mod manager;
pub mod plugin;
pub mod run;
pub mod subagents;
pub mod task_tool;
pub mod workflow_tool;

pub use plugin::{OrchestrationInput, OrchestrationPlugin, OrchestrationPluginError};
/// The delegation seam hosts implement (re-exported for callers).
pub use subagents::ChildExecutor;
