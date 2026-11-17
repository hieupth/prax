//! prax-tool-selector-cactus — shrink the advertised toolset per step
//! using an on-device selector.
//!
//! # What this crate is
//!
//! The `prax/tool-selector` service (experimental): given the current
//! query and the full `ToolSnapshot`, pick the subset of tools worth
//! advertising for this step — saving context tokens without hiding
//! capabilities. It is an **optimizer, never a guard**: when the engine
//! is absent or fails, the selector degrades to the **full toolset plus
//! a visible warning** — never silent, never blocking.
//!
//! # The production target
//!
//! Cactus Compute's Needle engine (on-device, purpose-built for tool
//! calling — maps `(query, tool list) → JSON function call`). Two
//! bindings cover the [`SelectorEngine`] seam:
//!
//! With no engine mounted (or one that fails), this crate's fallback
//! stays the degraded path instead of the only path.
//!
//! # The fallback (works today, feature off)
//!
//! [`HeuristicSelector`]: relevance scoring over tool names and
//! descriptions against query keywords — deterministic, dependency-free,
//! and honest about what it is.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-selector-cactus
//! cargo clippy -p prax-tool-selector-cactus --all-targets -- -D warnings
//! ```

pub mod selector;

pub use selector::{HeuristicSelector, Selection, SelectorEngine, ToolSelectorService};

/// The version-B bridge: the selector service as the per-step seam.
/// A clean selection is the advertised subset; a degraded one is
/// reported as the error — the caller then falls back to the full set
/// itself and surfaces the reason, keeping the degrade contract in ONE
/// place (the driver). The trait lives in prax-contract, so this
/// crate stays plugin-independent (swappable for any other engine).
impl prax_contract::tool::StepSelector for ToolSelectorService {
    fn advertise(
        &self,
        query: &str,
        snapshot: &prax_contract::tool::ToolSnapshot,
    ) -> Result<Vec<prax_contract::llm::ToolSchema>, String> {
        match self.select(query, snapshot) {
            Selection {
                degraded_to_full: false,
                schemas,
                ..
            } => Ok(schemas),
            Selection { note, .. } => Err(note),
        }
    }
}
