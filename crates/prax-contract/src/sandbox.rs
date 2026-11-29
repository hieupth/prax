//! The sandbox-preflight seam (published under the legacy rendezvous
//! `prax/sandbox`): the question
//! every command answers before it dispatches — "is this execution
//! confined?" — and the report or refusal that answers it.
//!
//! The confinement engine itself lives in the sandbox plugin, not here.
//! The command tool consumes THIS seam, so a different engine (bubblewrap
//! namespaces, a PTY sandbox, a test double) drops in without touching
//! the tool, and the tool never depends on the sandbox plugin. The
//! report and refusal vocabulary lives here because it crosses the
//! seam: the tool records the report as the settlement's receipt and
//! settles a refusal as a failure where nothing ran.

use crate::error::{Error, PolicyRef};

/// What execution mode a caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxMode {
    /// No confinement: the operator explicitly accepted the risk for
    /// trusted local development. Every report in this mode says so.
    Unconfined,
    /// Filesystem writes restricted to the workspace. **Not enforceable
    /// in M1** — requesting it fails closed.
    WorkspaceWrite,
    /// Read-only filesystem access. **Not enforceable in M1**.
    ReadOnly,
}

/// The preflight answer: what is actually enforced, with evidence.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EnforcementReport {
    /// Whether OS-level confinement is genuinely in force. `false` means
    /// unconfined-by-operator — visible, auditable, never silent.
    pub enforced: bool,
    /// Human-readable statement of what was (not) enforced.
    pub details: String,
    /// Machine-checkable evidence (empty until real confinement lands).
    pub evidence: serde_json::Value,
}

/// Failure of a sandbox preflight.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SandboxError {
    /// The requested mode cannot be enforced here; refusing instead of
    /// downgrading.
    #[error("refused: {mode:?} cannot be enforced in this build; no silent downgrade")]
    NotEnforceable {
        /// The mode that was asked for.
        mode: SandboxMode,
    },
}

impl From<SandboxError> for Error {
    fn from(error: SandboxError) -> Self {
        Self::SecurityDenied {
            policy: PolicyRef(error.to_string()),
        }
    }
}

/// The sandbox-preflight seam: answer for ONE command execution right
/// before it dispatches. MINIMAL on purpose — the only call the command
/// tool makes today; anything more is the engine's own API.
pub trait SandboxPreflight: Send + Sync {
    /// Answer the preflight question for `command`. Acceptance returns
    /// the enforcement evidence the caller records in its settlement
    /// receipt; the command itself rides in the evidence, so the audit
    /// trail names exactly what was preflighted.
    ///
    /// # Errors
    ///
    /// The sandbox's refusal (`SecurityDenied` semantics): the command
    /// must never spawn — fail closed, never a downgrade.
    fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError>;
}
