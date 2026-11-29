//! Provider routes: named endpoints the profile may switch between.

use prax_contract::llm::ModelRoute;

/// Which OpenAI-compatible flavor an endpoint speaks. All flavors stream
/// `data:` SSE lines terminated by a `[DONE]` sentinel; the flavor exists
/// so future wire differences have one place to live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Flavor {
    /// The `OpenAI` chat-completions wire format (also GLM/z.ai, vLLM,
    /// `DeepSeek` — anything faithfully OpenAI-compatible).
    OpenAi,
}

/// One configured endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteConfig {
    /// The name requests refer to (`ModelRoute.provider`).
    pub name: String,
    /// Base URL, e.g. `https://api.z.ai/api/paas/v4` or a test server.
    pub base_url: String,
    /// Environment variable holding the API key (never the key itself).
    pub api_key_env: String,
    /// Model id at this endpoint, e.g. `glm-4.7`.
    pub model: String,
    /// Wire flavor.
    pub flavor: Flavor,
}

impl RouteConfig {
    /// The contract-level route a request carries.
    #[must_use]
    pub fn model_route(&self) -> ModelRoute {
        ModelRoute {
            provider: self.name.clone(),
            model: self.model.clone(),
        }
    }
}

/// The route table resolved from the operator's `prax.toml`
/// configuration.
#[derive(Debug, Clone, Default)]
pub struct Routes {
    routes: Vec<RouteConfig>,
}

impl Routes {
    /// A table from route configs; later entries shadow earlier names.
    #[must_use]
    pub fn new(routes: Vec<RouteConfig>) -> Self {
        Self { routes }
    }

    /// The default GLM-on-z.ai route used by the shipped profile.
    #[must_use]
    pub fn glm_default() -> Self {
        Self::new(vec![RouteConfig {
            name: "glm".to_owned(),
            base_url: "https://api.z.ai/api/paas/v4".to_owned(),
            api_key_env: "GLM_API_KEY".to_owned(),
            model: "glm-4.7".to_owned(),
            flavor: Flavor::OpenAi,
        }])
    }

    /// Resolve a route by name.
    ///
    /// # Errors
    ///
    /// `None` when no route carries this name.
    pub fn resolve(&self, name: &str) -> Option<&RouteConfig> {
        self.routes.iter().rev().find(|route| route.name == name)
    }

    /// All configured route names.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.routes
            .iter()
            .map(|route| route.name.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_resolve_by_name() {
        let routes = Routes::new(vec![
            RouteConfig {
                name: "glm".to_owned(),
                base_url: "https://api.z.ai".to_owned(),
                api_key_env: "GLM_API_KEY".to_owned(),
                model: "glm-4.7".to_owned(),
                flavor: Flavor::OpenAi,
            },
            RouteConfig {
                name: "local".to_owned(),
                base_url: "http://127.0.0.1:9".to_owned(),
                api_key_env: "LOCAL_KEY".to_owned(),
                model: "qwen3".to_owned(),
                flavor: Flavor::OpenAi,
            },
        ]);
        assert_eq!(
            routes.resolve("glm").map(|route| route.model.as_str()),
            Some("glm-4.7")
        );
        assert!(routes.resolve("ghost").is_none());
        assert_eq!(routes.names(), vec!["glm", "local"]);
    }
}
