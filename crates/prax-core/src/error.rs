//! Host error taxonomy (docs/core/prax.md §3–§5).
//!
//! Every variant is a refusal or a teardown defect — the Host never
//! "degrades gracefully" past a violation: unknown provider code, duplicate
//! single-provider selection, a failed spawn, or a missing readiness signal
//! all abort the boot, roll back what was already spawned, and surface the
//! reason.

/// Failure of a Host boot, readiness check, or teardown.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum HostError {
    /// The trusted profile violates a documented rule (unknown service name,
    /// missing required service, or two providers selected for one
    /// single-provider service).
    #[error("profile rejected: {detail}")]
    Profile {
        /// What rule was violated, in operator-safe wording.
        detail: String,
    },
    /// The profile selected a plugin key the registry does not know. Boot
    /// refuses rather than loading unvetted code.
    #[error("unknown plugin key `{key}`")]
    UnknownPlugin {
        /// The unresolvable plugin key.
        key: String,
    },
    /// One plan entry failed to resolve or spawn.
    #[error("plugin `{resolve_key}` failed to start: {diagnostic}")]
    Boot {
        /// The entry's resolve key.
        resolve_key: String,
        /// Loader-normalized diagnostic.
        diagnostic: String,
    },
    /// A readiness probe did not observe its required service after spawn.
    #[error("service `{service}` did not become ready")]
    Readiness {
        /// The service that stayed missing.
        service: &'static str,
    },
    /// A fiber refused disposal during teardown or rollback.
    #[error("teardown of `{resolve_key}` failed: {diagnostic}")]
    Teardown {
        /// The entry whose disposal failed.
        resolve_key: String,
        /// Disposal diagnostic.
        diagnostic: String,
    },
}

/// A plugin factory refused to prepare its plugin from the entry config.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("plugin factory failed: {0}")]
pub struct FactoryError(
    /// Why preparation failed.
    pub String,
);

/// Bridge error returned to the loader when a registry lookup or factory
/// fails during plan execution.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("resolver: {0}")]
pub struct ResolverError(
    /// What failed, normalized for the loader boundary.
    pub String,
);

impl From<FactoryError> for ResolverError {
    fn from(error: FactoryError) -> Self {
        Self(error.to_string())
    }
}
