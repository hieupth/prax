//! Plugin registry: the Host's vetted set of loadable plugins.
//!
//! The registry maps a resolution key to a factory that prepares one plugin
//! from its JSON source configuration (the `cordis-loader`
//! [`prepare_plugin_json`] path — typed config validation happens inside the
//! plugin's own `prepare`, never in the Host). External plugin loading is a
//! separate, later trust decision (docs/core/prax.md §3); everything in
//! this registry is linked-in code the operator vetted.
//!
//! [`prepare_plugin_json`]: cordis_loader::resolver::prepare_plugin_json

use std::collections::BTreeMap;
use std::sync::Arc;

use cordis_core::PreparedPlugin;
use cordis_loader::resolver::{PluginRequest, prepare_plugin_json};
use serde::de::DeserializeOwned;

use crate::error::{FactoryError, ResolverError};

/// A factory prepares one plugin from its entry configuration.
pub type PluginFactory =
    Arc<dyn Fn(&serde_json::Value) -> Result<PreparedPlugin, FactoryError> + Send + Sync>;

/// The vetted, linked-in plugin set, keyed by resolution key.
#[derive(Clone, Default)]
pub struct PluginRegistry {
    factories: BTreeMap<String, PluginFactory>,
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRegistry")
            .field("keys", &self.factories.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl PluginRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom factory under `key`.
    pub fn register<F>(&mut self, key: &str, factory: F)
    where
        F: Fn(&serde_json::Value) -> Result<PreparedPlugin, FactoryError> + Send + Sync + 'static,
    {
        self.factories.insert(key.to_owned(), Arc::new(factory));
    }

    /// Register a cloneable plugin whose `Config` deserializes from JSON;
    /// each plan entry gets a fresh `prepare` from the entry configuration.
    ///
    /// # Errors
    ///
    /// The factory fails with [`FactoryError`] when the entry configuration
    /// does not deserialize into `P::Config` or `P::prepare` rejects it.
    pub fn register_plugin<P>(&mut self, key: &str, plugin: P)
    where
        P: cordis_core::Plugin + Clone + Send + Sync + 'static,
        P::Config: DeserializeOwned,
        P::PrepareError: std::error::Error,
    {
        self.register(key, move |config: &serde_json::Value| {
            prepare_plugin_json(plugin.clone(), config)
                .map_err(|error| FactoryError(error.to_string()))
        });
    }

    /// Whether `key` names a registered plugin.
    pub fn contains_key(&self, key: &str) -> bool {
        self.factories.contains_key(key)
    }

    /// Number of registered plugins.
    pub fn len(&self) -> usize {
        self.factories.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.factories.is_empty()
    }

    /// Resolve one loader request; `Ok(None)` means "not my key", which the
    /// loader treats as an unresolved reference.
    ///
    /// # Errors
    ///
    /// Returns [`ResolverError`] when the key is unknown or the factory
    /// refuses the configuration.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the `PluginResolver` blanket impl hands each request by value"
    )]
    pub fn resolve(
        &self,
        request: PluginRequest<'_>,
    ) -> Result<Option<PreparedPlugin>, ResolverError> {
        let Some(factory) = self.factories.get(request.resolve_key()) else {
            return Ok(None);
        };
        factory(request.config())
            .map(Some)
            .map_err(ResolverError::from)
    }
}
