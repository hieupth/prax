//! Stack configuration: the `prax.toml` file format, its environment
//! overrides, and the model route table the boot and the summarizer
//! share.

use std::path::PathBuf;

use prax_llm_openai_provider::routes::{RouteConfig, Routes};

/// The model route table (one route today).
#[must_use]
pub fn route() -> Routes {
    Routes::new(vec![route_config()])
}

/// The single route config: `prax.toml` `[llm]` first, then env
/// overrides (`PRAX_LLM_BASE_URL` / `PRAX_LLM_MODEL` /
/// `PRAX_LLM_API_KEY_ENV`), then the GLM default.
#[must_use]
pub fn route_config() -> RouteConfig {
    let mut config = config_llm_route();
    if let Ok(base) = std::env::var("PRAX_LLM_BASE_URL") {
        config.base_url = base;
    }
    if let Ok(model) = std::env::var("PRAX_LLM_MODEL") {
        config.name.clone_from(&model);
        config.model = model;
    }
    if let Ok(key_env) = std::env::var("PRAX_LLM_API_KEY_ENV") {
        config.api_key_env = key_env;
    }
    config
}

/// The `[llm]` section of `prax.toml` if present, else the GLM default.
fn config_llm_route() -> RouteConfig {
    let Some(table) = load_toml() else {
        return glm_default();
    };
    let llm = table.get("llm");
    let get = |key: &str| llm.and_then(|s| s.get(key)).and_then(|v| v.as_str());
    RouteConfig {
        name: get("name").unwrap_or("glm").to_owned(),
        base_url: get("base_url")
            .unwrap_or("https://api.z.ai/api/paas/v4")
            .to_owned(),
        api_key_env: get("api_key_env").unwrap_or("GLM_API_KEY").to_owned(),
        model: get("model").unwrap_or("glm-4.7").to_owned(),
        flavor: prax_llm_openai_provider::routes::Flavor::OpenAi,
    }
}

fn glm_default() -> RouteConfig {
    RouteConfig {
        name: "glm".to_owned(),
        base_url: "https://api.z.ai/api/paas/v4".to_owned(),
        api_key_env: "GLM_API_KEY".to_owned(),
        model: "glm-4.7".to_owned(),
        flavor: prax_llm_openai_provider::routes::Flavor::OpenAi,
    }
}

/// Load `prax.toml` from the cwd (None when absent). A file that fails
/// to parse is NOT absent: the operator's config is ignored only after
/// a loud stderr warning naming the parse error, because a silent
/// default boot looks exactly like their config in force.
#[expect(
    clippy::print_stderr,
    reason = "config problems are operator-facing and belong on stderr"
)]
fn load_toml() -> Option<toml::Table> {
    let Ok(text) = std::fs::read_to_string("prax.toml") else {
        return None; // absent: the normal no-config case, silent.
    };
    match toml::from_str(&text) {
        Ok(table) => Some(table),
        Err(error) => {
            eprintln!(
                "prax: warning: prax.toml is present but not valid TOML ({error}); \
                 ignoring it and booting the built-in defaults — fix or remove the file"
            );
            None
        }
    }
}

/// The whole file-backed config: `[llm]`, `[server]`, `[workspace]`,
/// `[selector]` — every field with a default, env where noted.
#[derive(Clone)]
pub struct FileConfig {
    /// Gateway port (env `PRAX_PORT` wins).
    pub port: u16,
    /// Gateway bearer token (env `PRAX_GATEWAY_TOKEN` wins); handed to
    /// the gateway as data at boot (None = auth off, loopback-only).
    pub token: Option<String>,
    /// Workspace root (env `PRAX_WORKSPACE` wins).
    pub workspace: PathBuf,
    /// Data dir (env `PRAX_DATA_DIR` wins).
    pub data_dir: PathBuf,
    /// Mount the heuristic step selector.
    pub selector: bool,
}

impl std::fmt::Debug for FileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a secret: its presence is diagnosable, its value
        // is not printed — the same rule `StackConfig` follows.
        f.debug_struct("FileConfig")
            .field("port", &self.port)
            .field("token", &self.token.is_some())
            .field("workspace", &self.workspace)
            .field("data_dir", &self.data_dir)
            .field("selector", &self.selector)
            .finish()
    }
}

/// Read `prax.toml` + env overrides into a [`FileConfig`].
#[expect(
    clippy::print_stderr,
    reason = "config problems are operator-facing and belong on stderr"
)]
#[must_use]
pub fn load_config() -> FileConfig {
    let table = load_toml().unwrap_or_default();
    let section = |name: &str| table.get(name);
    let port = std::env::var("PRAX_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .or_else(|| {
            section("server")
                .and_then(|s| s.get("port"))
                .and_then(toml::Value::as_integer)
                .and_then(|v| u16::try_from(v).ok())
        })
        .unwrap_or(7481);
    let token_from_file = section("server")
        .and_then(|s| s.get("token"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let token = std::env::var("PRAX_GATEWAY_TOKEN").ok().or(token_from_file);
    let workspace = std::env::var("PRAX_WORKSPACE")
        .map(PathBuf::from)
        .ok()
        .or_else(|| {
            section("workspace")
                .and_then(|s| s.get("root"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let data_dir = std::env::var("PRAX_DATA_DIR")
        .map(PathBuf::from)
        .ok()
        .or_else(|| {
            section("workspace")
                .and_then(|s| s.get("data_dir"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/tmp/prax-data"));
    let selector = match section("selector")
        .and_then(|s| s.get("engine"))
        .and_then(|v| v.as_str())
    {
        None => false,
        Some("heuristic") => true,
        Some(engine) => {
            eprintln!(
                "prax: warning: prax.toml [selector] engine = \"{engine}\" is not a \
                 known engine (known: \"heuristic\"); step selection is disabled"
            );
            false
        }
    };
    FileConfig {
        port,
        token,
        workspace,
        data_dir,
        selector,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bearer token is a secret: Debug says that one is configured
    /// and never prints its value.
    #[test]
    fn debug_never_prints_the_gateway_token() {
        let config = FileConfig {
            port: 7481,
            token: Some("top-secret-bearer".to_owned()),
            workspace: PathBuf::from("/ws"),
            data_dir: PathBuf::from("/data"),
            selector: false,
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("token: true"), "{rendered}");
        assert!(
            !rendered.contains("top-secret-bearer"),
            "the bearer leaked through Debug: {rendered}"
        );
    }
}
