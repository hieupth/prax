//! Trusted provider profile (docs/core/prax.md §2).
//!
//! A profile is an ordered set of provider selections: which plugin provides
//! which service, with the plugin's source configuration. Validation is the
//! Host's first fail-closed gate — an invalid profile never reaches the
//! loader, so no partial system can start.

use std::collections::BTreeSet;

use crate::error::HostError;
use crate::resolver::PluginRegistry;

/// One provider selection: plugin `plugin` publishes service `service`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSelection {
    /// Cordis service name the selected plugin must publish.
    pub service: &'static str,
    /// Registry key of the selected plugin.
    pub plugin: &'static str,
    /// Source configuration handed to the plugin's prepare step. JSON
    /// `null` selects unit configuration.
    pub config: serde_json::Value,
}

impl ProviderSelection {
    /// Select `plugin` as the provider of `service` with unit configuration.
    pub fn new(service: &'static str, plugin: &'static str) -> Self {
        Self {
            service,
            plugin,
            config: serde_json::Value::Null,
        }
    }

    /// Attach non-unit source configuration to this selection.
    #[must_use]
    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = config;
        self
    }
}

/// A validated-in-Rust trusted profile (docs/core/prax.md §2: the wire
/// format of server configuration is a separate, later decision; this is
/// the semantic shape the Host consumes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrustedProfile {
    /// Services the boot requires to resolve at least one provider for.
    pub required: Vec<&'static str>,
    /// Ordered provider selections; spawn order follows this order.
    pub selections: Vec<ProviderSelection>,
}

impl TrustedProfile {
    /// Reject the profile if it violates a documented rule:
    ///
    /// 1. every selected service must be a known catalogue name;
    /// 2. every selected plugin key must exist in the registry;
    /// 3. no service may have two providers (single-provider cardinality,
    ///    contract §1);
    /// 4. every required service must have a selection.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Profile`] or [`HostError::UnknownPlugin`] with
    /// the first violated rule.
    pub fn validate(
        &self,
        known_services: &[&str],
        registry: &PluginRegistry,
    ) -> Result<(), HostError> {
        let mut seen_services = BTreeSet::new();
        for selection in &self.selections {
            if !known_services.contains(&selection.service) {
                return Err(HostError::Profile {
                    detail: format!("selection targets unknown service `{}`", selection.service),
                });
            }
            if !registry.contains_key(selection.plugin) {
                return Err(HostError::UnknownPlugin {
                    key: selection.plugin.to_owned(),
                });
            }
            if !seen_services.insert(selection.service) {
                return Err(HostError::Profile {
                    detail: format!(
                        "service `{}` has two selected providers; single-provider cardinality is violated",
                        selection.service
                    ),
                });
            }
        }
        for required in &self.required {
            if !seen_services.contains(required) {
                return Err(HostError::Profile {
                    detail: format!("required service `{required}` has no provider"),
                });
            }
        }
        Ok(())
    }
}
