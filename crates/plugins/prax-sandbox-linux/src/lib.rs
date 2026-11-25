//! prax-sandbox-linux — honest process confinement, M1 modes.
//!
//! # What this crate is
//!
//! The sandbox plugin. Its M1 job is **honesty first**: it answers the
//! preflight question "is this execution confined?" with a report that
//! never overclaims, and it refuses — fail closed — modes it cannot
//! enforce on this machine.
//!
//! Two things are true in M1 and the report says both:
//!
//! - the only available mode is **unconfined**, which the operator must
//!   opt into explicitly in the trusted profile (`allow_unconfined_host`
//!   semantics live in the host profile; this service records the audit
//!   fact);
//! - requesting any enforced mode (`workspace-write`, `read-only`) is
//!   refused with `SecurityDenied` — **no silent downgrade** to
//!   unconfined ever happens.
//!
//! Real confinement is the [`bwrap`] engine beside this one: selected
//! explicitly (`[sandbox] mode = "bwrap"`), it answers the same
//! [`SandboxService::preflight`] seam with `enforced: true` and
//! machine-checked evidence, so callers cannot tell the difference
//! between claimed and proven confinement — the report carries the
//! proof.
//!
//! # Quick tour
//!
//! ```
//! use prax_sandbox_linux::{SandboxMode, SandboxService};
//!
//! let sandbox = SandboxService::unconfined_by_operator();
//! let report = sandbox.preflight(&SandboxMode::Unconfined).expect("honest report");
//! assert!(!report.enforced, "M1 never claims confinement it cannot prove");
//! assert!(report.details.contains("NOT enforced"));
//!
//! // Asking for real confinement in M1 fails closed instead of downgrading:
//! assert!(sandbox.preflight(&SandboxMode::WorkspaceWrite).is_err());
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-sandbox-linux
//! cargo clippy -p prax-sandbox-linux --all-targets -- -D warnings
//! ```

/// The preflight vocabulary is contract-owned (the sandbox-preflight seam
/// carries it); re-exported so existing paths keep working.
pub use prax_contract::sandbox::{EnforcementReport, SandboxError, SandboxMode};

/// The bubblewrap engine: real OS-level confinement beside the
/// honest-unconfined engine. Selected explicitly, never by default.
pub mod bwrap;

pub use bwrap::{
    BWRAP_BIN, BwrapConfig, BwrapExecutor, BwrapSandboxInput, BwrapSandboxPlugin,
    BwrapSandboxPluginError, BwrapSandboxService, BwrapSelectError, SandboxEngine, bwrap_argv,
};

/// The sandbox service (`prax/sandbox`). Constructed by the plugin from
/// the trusted profile's explicit unconfined opt-in.
pub struct SandboxService {
    operator_opted_in: bool,
}

impl std::fmt::Debug for SandboxService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxService")
            .field("operator_opted_in", &self.operator_opted_in)
            .finish()
    }
}

impl cordis_core::Service for SandboxService {
    const NAME: &'static str = <prax_contract::service::Sandbox as cordis_core::Service>::NAME;
}

impl SandboxService {
    /// The opted-in M1 service: the operator explicitly accepted
    /// unconfined execution.
    #[must_use]
    pub fn unconfined_by_operator() -> Self {
        Self {
            operator_opted_in: true,
        }
    }

    /// The fail-closed sibling: the trusted profile did NOT record the
    /// operator's unconfined opt-in, and this build cannot enforce any
    /// confined mode — so every preflight refuses rather than silently
    /// downgrading. For postures (and tests) that must prove refusal.
    #[must_use]
    pub fn opt_in_absent() -> Self {
        Self {
            operator_opted_in: false,
        }
    }

    /// Answer the preflight question for one execution. Never overclaims
    /// and never silently downgrades: enforced modes that cannot be
    /// proven here are refused with [`SandboxError::NotEnforceable`].
    ///
    /// # Errors
    ///
    /// [`SandboxError::NotEnforceable`] for any mode this build cannot
    /// enforce.
    pub fn preflight(&self, mode: &SandboxMode) -> Result<EnforcementReport, SandboxError> {
        match mode {
            SandboxMode::Unconfined => {
                if !self.operator_opted_in {
                    return Err(SandboxError::NotEnforceable { mode: *mode });
                }
                Ok(EnforcementReport {
                    enforced: false,
                    details: "unconfined by explicit operator opt-in; OS isolation is NOT enforced"
                        .to_owned(),
                    evidence: serde_json::json!({
                        "mode": "unconfined",
                        "operator_opt_in": true,
                        "enforcement": "none",
                    }),
                })
            }
            // `WorkspaceWrite`, `ReadOnly`, and any mode a newer
            // contract adds: nothing else is enforceable in this build,
            // and every such ask fails closed.
            _ => Err(SandboxError::NotEnforceable { mode: *mode }),
        }
    }

    /// Answer the preflight question for ONE command execution under the
    /// platform profile this service was built from. This is the hook a
    /// command executor calls before dispatch: acceptance returns the
    /// enforcement evidence the executor records in its checkpoint
    /// receipt, and a refusal (with `SecurityDenied` semantics) means
    /// the command must never spawn. The command itself rides in the
    /// evidence, so the audit trail names exactly what was preflighted.
    ///
    /// # Errors
    ///
    /// [`SandboxError::NotEnforceable`] when this service's profile
    /// cannot answer for the execution (fail closed, never a downgrade).
    pub fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        // The command executes under the profile's one M1 mode, and the
        // mode preflight carries the fail-closed refusals — route
        // through it so both answers can never drift apart.
        let mut report = self.preflight(&SandboxMode::Unconfined)?;
        report.details = format!("command preflight: {}", report.details);
        report.evidence["command"] = serde_json::Value::String(command.to_owned());
        Ok(report)
    }
}

/// The same engine through the CONTRACT seam: the command tool
/// preflights through `SandboxPreflight` and never names this crate —
/// a different engine publishes the same slot without touching the tool.
/// Forwards to the inherent sibling (inherent methods win name
/// resolution, so the forwarding cannot recurse).
impl prax_contract::sandbox::SandboxPreflight for SandboxService {
    fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        self.preflight_command(command)
    }
}

/// Cordis plugin publishing the sandbox service over the operator's
/// explicit unconfined opt-in.
#[derive(Debug, Clone, Default)]
pub struct SandboxPlugin {
    _private: (),
}

/// Prepared input: the sealed service.
#[derive(Debug)]
pub struct SandboxInput {
    service: std::sync::Arc<SandboxService>,
}

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("sandbox plugin failed: {0}")]
pub struct SandboxPluginError(pub String);

impl SandboxPlugin {
    /// Publish the operator-opted-in unconfined sandbox.
    #[must_use]
    pub fn unconfined_by_operator() -> Self {
        Self::default()
    }
}

impl cordis_core::Plugin for SandboxPlugin {
    type Config = ();
    type Input = SandboxInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = SandboxPluginError;

    fn prepare(&self, (): ()) -> Result<SandboxInput, std::convert::Infallible> {
        Ok(SandboxInput {
            service: std::sync::Arc::new(SandboxService::unconfined_by_operator()),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(
        &self,
        ctx: cordis_core::Context,
        input: &SandboxInput,
    ) -> Result<(), Self::ApplyError> {
        let _publication = ctx
            .provide(std::sync::Arc::clone(&input.service))
            .map_err(|error| SandboxPluginError(error.to_string()))?;
        // The CONTRACT seam goes beside the concrete service
        // (`prax/sandbox-preflight`): the command tool resolves
        // `SandboxPreflightSlot` and sees only the trait — never this
        // crate's concrete engine. Move-and-coerce: `Arc::clone` would
        // infer T before the unsizing coercion and fail to typecheck.
        let preflight = std::sync::Arc::clone(&input.service);
        let preflight: std::sync::Arc<dyn prax_contract::sandbox::SandboxPreflight> = preflight;
        let _preflight_publication = ctx
            .provide(std::sync::Arc::new(
                prax_contract::sandbox::SandboxPreflightSlot { preflight },
            ))
            .map_err(|error| SandboxPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::error::Error;

    #[test]
    fn unconfined_report_never_overclaims() {
        let sandbox = SandboxService::unconfined_by_operator();
        let report = sandbox
            .preflight(&SandboxMode::Unconfined)
            .expect("honest report");
        assert!(!report.enforced);
        assert!(report.details.contains("NOT enforced"));
    }

    #[test]
    fn enforced_modes_fail_closed_instead_of_downgrading() {
        let sandbox = SandboxService::unconfined_by_operator();
        for mode in [SandboxMode::WorkspaceWrite, SandboxMode::ReadOnly] {
            let error = sandbox.preflight(&mode).expect_err("must refuse");
            assert!(
                matches!(error, SandboxError::NotEnforceable { .. }),
                "got {error:?} for {mode:?}"
            );
        }
    }

    #[test]
    fn refusing_maps_to_security_denied() {
        let error = Error::from(SandboxError::NotEnforceable {
            mode: SandboxMode::ReadOnly,
        });
        assert!(matches!(error, Error::SecurityDenied { .. }));
    }

    #[test]
    fn command_preflight_names_the_command_and_never_overclaims() {
        let sandbox = SandboxService::unconfined_by_operator();
        let report = sandbox
            .preflight_command("cargo build")
            .expect("the opted-in profile answers for one command");
        assert!(!report.enforced, "M1 never claims confinement");
        assert!(report.details.contains("NOT enforced"));
        assert_eq!(
            report.evidence["command"], "cargo build",
            "the evidence names exactly what was preflighted"
        );
    }

    #[test]
    fn opt_in_absent_refuses_every_command_fail_closed() {
        let sandbox = SandboxService::opt_in_absent();
        let error = sandbox
            .preflight_command("echo hi")
            .expect_err("no opt-in means no preflight answer");
        assert!(
            matches!(error, SandboxError::NotEnforceable { .. }),
            "refused instead of silently downgrading: {error:?}"
        );
        assert!(
            matches!(Error::from(error), Error::SecurityDenied { .. }),
            "a refusal is a SecurityDenied, the contract's policy verdict"
        );
    }
}
