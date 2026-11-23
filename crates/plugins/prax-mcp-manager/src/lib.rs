//! prax-mcp-manager — MCP connection lifecycle, M1 zero-server state.
//!
//! # What this crate is
//!
//! The `prax/mcp-manager` service: it owns MCP server connections.
//! In M1 the trusted profile configures **zero** servers — a valid,
//! deliberate state — so this publishes a manager with an empty registry
//! whose every operation answers honestly: `status` lists nothing,
//! `configure` is refused (config comes from the trusted profile, not
//! from clients). Real stdio/HTTP transports land post-M1 behind the
//! same service.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-mcp-manager
//! ```

/// One configured MCP server (empty in M1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEntry {
    /// The configured name.
    pub name: String,
    /// Transport hint (stdio command or URL) — none in M1.
    pub transport: String,
}

/// The manager service (`prax/mcp-manager`).
#[derive(Debug, Clone, Default)]
pub struct McpManagerService {
    servers: Vec<ServerEntry>,
}

impl cordis_core::Service for McpManagerService {
    const NAME: &'static str = <prax_contract::service::McpManager as cordis_core::Service>::NAME;
}

/// Failure of a manager operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum McpError {
    /// Client-driven configuration is not allowed in any M1 build: the
    /// trusted profile owns the server list.
    #[error("mcp servers are configured by the trusted profile, not by clients")]
    ConfigureRefused,
    /// No server carries this name.
    #[error("no mcp server named `{0}`")]
    UnknownServer(String),
}

impl McpManagerService {
    /// A manager over the configured server list (empty in M1).
    #[must_use]
    pub fn new(servers: Vec<ServerEntry>) -> Self {
        Self { servers }
    }

    /// The configured servers (empty in M1).
    #[must_use]
    pub fn status(&self) -> &[ServerEntry] {
        &self.servers
    }

    /// Refuse client-driven configuration — the model cannot install or
    /// modify servers, ever.
    ///
    /// # Errors
    ///
    /// [`McpError::ConfigureRefused`] always, by design.
    pub fn configure(&self) -> Result<(), McpError> {
        Err(McpError::ConfigureRefused)
    }

    /// Look up one server.
    ///
    /// # Errors
    ///
    /// [`McpError::UnknownServer`] when the name is not configured.
    pub fn server(&self, name: &str) -> Result<&ServerEntry, McpError> {
        self.servers
            .iter()
            .find(|server| server.name == name)
            .ok_or_else(|| McpError::UnknownServer(name.to_owned()))
    }
}

/// Cordis plugin publishing the manager (M1: zero servers).
#[derive(Debug, Clone, Default)]
pub struct McpManagerPlugin;

/// Prepared input: the sealed (empty) manager.
#[derive(Debug, Clone, Default)]
pub struct McpManagerInput {
    service: std::sync::Arc<McpManagerService>,
}

/// Failure while publishing the manager service.
#[derive(Debug, thiserror::Error)]
#[error("mcp-manager plugin failed: {0}")]
pub struct McpManagerPluginError(
    /// The underlying publication failure.
    pub String,
);

impl cordis_core::Plugin for McpManagerPlugin {
    type Config = ();
    type Input = McpManagerInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = McpManagerPluginError;

    fn prepare(&self, (): ()) -> Result<McpManagerInput, std::convert::Infallible> {
        Ok(McpManagerInput {
            service: std::sync::Arc::new(McpManagerService::new(Vec::new())),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(
        &self,
        ctx: cordis_core::Context,
        input: &McpManagerInput,
    ) -> Result<(), Self::ApplyError> {
        let _publication = ctx
            .provide(std::sync::Arc::clone(&input.service))
            .map_err(|error| McpManagerPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cordis_core::Plugin as _;

    #[test]
    fn zero_servers_is_a_valid_state() {
        let manager = McpManagerService::default();
        assert_eq!(manager.status().len(), 0, "zero servers in M1");
        assert!(manager.server("anything").is_err());
    }

    #[test]
    fn client_configuration_is_always_refused() {
        let manager = McpManagerService::default();
        assert_eq!(manager.configure(), Err(McpError::ConfigureRefused));
    }

    #[tokio::test]
    async fn a_refused_publication_fails_the_plugin_apply() {
        let plugin = McpManagerPlugin;
        let input = plugin.prepare(()).expect("infallible prepare");
        let ctx = cordis_core::Context::new();
        // Squat the exact `prax/mcp-manager` slot first: the plugin's own
        // publication is then refused (DuplicatePublication), and a
        // fail-closed apply must surface that refusal instead of dropping
        // it and reporting boot success with the service missing.
        let _squatting_publication = ctx
            .provide(std::sync::Arc::new(McpManagerService::default()))
            .expect("squatting publication");
        let error = plugin
            .apply(ctx, &input)
            .await
            .expect_err("a refused publication must fail the plugin apply");
        let message = error.to_string();
        assert!(
            message.contains("prax/mcp-manager"),
            "error names the conflicting service: {message}"
        );
        assert!(
            message.contains("already has a publication"),
            "error names the refusal kind: {message}"
        );
    }
}
