//! prax-tool-files — workspace file tools: read, write, edit.
//!
//! # What this crate is
//!
//! Three `tool-files/*` capabilities confined to one workspace root:
//! every path resolves lexically against the root and escapes (`..`,
//! absolute-ish joins) are refused. Writes are atomic (tmp + rename),
//! edits refuse ambiguous matches instead of guessing, reads are bounded
//! (512 KiB). M1 confinement is lexical; the kernel-boundary hardening
//! (dir-fds, symlink/TOCTOU) lands with real sandbox confinement — the
//! refusal paths are already the same.
//!
//! # Quick tour
//!
//! ```
//! use prax_tools::registry::ToolRegistryService;
//! use prax_tools::files::WorkspaceRoot;
//! use std::sync::Arc;
//!
//! let registry = ToolRegistryService::new();
//! let root = WorkspaceRoot::new(std::env::temp_dir().join("prax-files-tour"));
//! prax_tools::files::register_all(&registry, root)
//!     .expect("registers read/write/edit");
//! assert_eq!(registry.snapshot().schemas.len(), 3);
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-files
//! cargo clippy -p prax-tool-files --all-targets -- -D warnings
//! ```

use std::path::PathBuf;

use cordis_core::{Context, Plugin};

use crate::files::WorkspaceRoot;
use crate::registry::ToolRegistryService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-files plugin failed: {0}")]
pub struct ToolFilesPluginError(pub String);

/// Cordis plugin registering the three file tools over one workspace
/// root. Resolve after `tools`.
#[derive(Debug, Clone)]
pub struct ToolFilesPlugin {
    root: PathBuf,
}

/// Prepared input: the sealed root.
#[derive(Debug)]
pub struct ToolFilesInput {
    root: WorkspaceRoot,
}

impl ToolFilesPlugin {
    /// Register file tools confined to `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Plugin for ToolFilesPlugin {
    type Config = ();
    type Input = ToolFilesInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolFilesPluginError;

    fn prepare(&self, (): ()) -> Result<ToolFilesInput, std::convert::Infallible> {
        Ok(ToolFilesInput {
            root: WorkspaceRoot::new(self.root.clone()),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ToolFilesInput) -> Result<(), Self::ApplyError> {
        let registry = ctx.try_service::<ToolRegistryService>().map_err(|error| {
            ToolFilesPluginError(format!(
                "file tools register into the tool registry; spawn `tools` first: {error}"
            ))
        })?;
        crate::files::register_all(&registry, input.root.clone())
            .map_err(|error| ToolFilesPluginError(error.to_string()))?;
        Ok(())
    }
}
