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
    route_config_from(load_toml().as_ref(), |name| std::env::var(name).ok())
}

/// Pure core of [`route_config`]: the file table and the env lookup are
/// handed in, so precedence (env beats file beats default) is testable.
fn route_config_from(
    table: Option<&toml::Table>,
    env: impl Fn(&str) -> Option<String>,
) -> RouteConfig {
    let mut config = config_llm_route_from(table);
    if let Some(base) = env("PRAX_LLM_BASE_URL") {
        config.base_url = base;
    }
    if let Some(model) = env("PRAX_LLM_MODEL") {
        config.name.clone_from(&model);
        config.model = model;
    }
    if let Some(key_env) = env("PRAX_LLM_API_KEY_ENV") {
        config.api_key_env = key_env;
    }
    config
}

/// The `[llm]` section of the config table if present, else the GLM
/// default.
fn config_llm_route_from(table: Option<&toml::Table>) -> RouteConfig {
    let llm = table.and_then(|t| t.get("llm"));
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

/// Load `prax.toml` from the cwd (None when absent). A file that fails
/// to parse is NOT absent: the operator's config is ignored only after
/// a loud stderr warning naming the parse error, because a silent
/// default boot looks exactly like their config in force.
#[expect(
    clippy::print_stderr,
    reason = "config problems are operator-facing and belong on stderr"
)]
fn load_toml() -> Option<toml::Table> {
    let text = std::fs::read_to_string("prax.toml").ok();
    let (table, warnings) = parse_toml(text.as_deref());
    for warning in warnings {
        eprintln!("prax: warning: {warning}");
    }
    table
}

/// Pure parse of `prax.toml` text: absent text is the normal no-config
/// case (silent); present-but-invalid text degrades to no config WITH a
/// warning the caller must emit.
fn parse_toml(text: Option<&str>) -> (Option<toml::Table>, Vec<String>) {
    let Some(text) = text else {
        return (None, Vec::new());
    };
    match toml::from_str(text) {
        Ok(table) => (Some(table), Vec::new()),
        Err(error) => (
            None,
            vec![format!(
                "prax.toml is present but not valid TOML ({error}); \
                 ignoring it and booting the built-in defaults — fix or \
                 remove the file"
            )],
        ),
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
    let text = std::fs::read_to_string("prax.toml").ok();
    let (table, parse_warnings) = parse_toml(text.as_deref());
    let (config, warnings) = load_config_from(
        table.as_ref(),
        |name| std::env::var(name).ok(),
        || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    );
    for warning in parse_warnings.into_iter().chain(warnings) {
        eprintln!("prax: warning: {warning}");
    }
    config
}

/// Pure core of [`load_config`]: the file table, the env lookup, and
/// the cwd fallback are handed in, so precedence (env beats file beats
/// default) is testable. The workspace falls back to `cwd()` only when
/// neither env nor file names one. Warnings (an unknown selector
/// engine) come back to the caller instead of going to stderr, so the
/// wrapper owns all output.
fn load_config_from(
    table: Option<&toml::Table>,
    env: impl Fn(&str) -> Option<String>,
    cwd: impl FnOnce() -> PathBuf,
) -> (FileConfig, Vec<String>) {
    let section = |name: &str| table.and_then(|t| t.get(name));
    let port = env("PRAX_PORT")
        .and_then(|p| p.parse().ok())
        .or_else(|| {
            section("server")
                .and_then(|s| s.get("port"))
                .and_then(toml::Value::as_integer)
                .and_then(|v| u16::try_from(v).ok())
        })
        .unwrap_or(7481);
    let token = env("PRAX_GATEWAY_TOKEN").or_else(|| {
        section("server")
            .and_then(|s| s.get("token"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    });
    let workspace = env("PRAX_WORKSPACE")
        .map(PathBuf::from)
        .or_else(|| {
            section("workspace")
                .and_then(|s| s.get("root"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        })
        .unwrap_or_else(cwd);
    let data_dir = env("PRAX_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            section("workspace")
                .and_then(|s| s.get("data_dir"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/tmp/prax-data"));
    let mut warnings = Vec::new();
    let selector = match section("selector")
        .and_then(|s| s.get("engine"))
        .and_then(|v| v.as_str())
    {
        None => false,
        Some("heuristic") => true,
        Some(engine) => {
            warnings.push(format!(
                "prax.toml [selector] engine = \"{engine}\" is not a \
                 known engine (known: \"heuristic\"); step selection is \
                 disabled"
            ));
            false
        }
    };
    (
        FileConfig {
            port,
            token,
            workspace,
            data_dir,
            selector,
        },
        warnings,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).expect("test TOML parses")
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// A fake env: exactly the handed-in pairs, nothing live.
    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn env_beats_file_beats_default() {
        let config_table = table(
            "[server]\nport = 8000\ntoken = \"file-token\"\n\n[workspace]\n\
             root = \"/ws\"\ndata_dir = \"/data\"\n\n[selector]\nengine = \"heuristic\"\n",
        );
        let (file_only, warnings) = load_config_from(Some(&config_table), no_env, || {
            PathBuf::from("/cwd-fallback")
        });
        assert_eq!(file_only.port, 8000, "the file port applies without env");
        assert_eq!(
            file_only.token.as_deref(),
            Some("file-token"),
            "the file token applies without env"
        );
        assert_eq!(file_only.workspace, PathBuf::from("/ws"));
        assert_eq!(file_only.data_dir, PathBuf::from("/data"));
        assert!(
            file_only.selector,
            "engine = \"heuristic\" enables the selector"
        );
        assert!(
            warnings.is_empty(),
            "a known engine produces no warning: {warnings:?}"
        );

        let (with_env, _) = load_config_from(
            Some(&config_table),
            env_of(&[
                ("PRAX_PORT", "9999"),
                ("PRAX_GATEWAY_TOKEN", "env-token"),
                ("PRAX_WORKSPACE", "/env-ws"),
                ("PRAX_DATA_DIR", "/env-data"),
            ]),
            || PathBuf::from("/cwd-fallback"),
        );
        assert_eq!(with_env.port, 9999, "env beats the file for port");
        assert_eq!(
            with_env.token.as_deref(),
            Some("env-token"),
            "env beats the file for token"
        );
        assert_eq!(with_env.workspace, PathBuf::from("/env-ws"));
        assert_eq!(with_env.data_dir, PathBuf::from("/env-data"));
        assert!(
            with_env.selector,
            "the selector has no env override; the file still applies"
        );

        // Neither file nor env: the defaults, and the workspace falls
        // back to the handed-in cwd.
        let (defaults, warnings) =
            load_config_from(None, no_env, || PathBuf::from("/cwd-fallback"));
        assert_eq!(defaults.port, 7481, "the default port applies");
        assert_eq!(defaults.token, None, "no token without file or env");
        assert_eq!(
            defaults.workspace,
            PathBuf::from("/cwd-fallback"),
            "the workspace falls back to the handed-in cwd"
        );
        assert_eq!(defaults.data_dir, PathBuf::from("/tmp/prax-data"));
        assert!(!defaults.selector, "no engine configured: selector off");
        assert!(warnings.is_empty(), "an absent config warns nothing");
    }

    #[test]
    fn an_unknown_selector_engine_warns_and_stays_disabled() {
        let config_table = table("[selector]\nengine = \"oracle\"\n");
        let (config, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert!(
            !config.selector,
            "an unknown engine never enables selection"
        );
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        let warning = warnings.first().map(String::as_str).unwrap_or_default();
        assert!(
            warning.contains("oracle") && warning.contains("not a known engine"),
            "the warning names the engine and the consequence: {warning}"
        );
    }

    #[test]
    fn invalid_toml_degrades_to_no_config_with_a_warning() {
        let (degraded, warnings) = parse_toml(Some("this is [ not toml"));
        assert!(degraded.is_none(), "invalid TOML degrades to no config");
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        let warning = warnings.first().map(String::as_str).unwrap_or_default();
        assert!(
            warning.contains("not valid TOML"),
            "the warning names the problem: {warning}"
        );

        let (absent, warnings) = parse_toml(None);
        assert!(absent.is_none(), "absent text is no config");
        assert!(
            warnings.is_empty(),
            "absence is the normal silent case: {warnings:?}"
        );
    }

    #[test]
    fn route_env_beats_file_beats_default() {
        let config_table = table("[llm]\nbase_url = \"http://file:1\"\nmodel = \"file-model\"\n");
        let file_only = route_config_from(Some(&config_table), no_env);
        assert_eq!(
            file_only.base_url, "http://file:1",
            "the file route applies"
        );
        assert_eq!(file_only.model, "file-model");
        assert_eq!(
            file_only.name, "glm",
            "a field the file omits keeps its default"
        );

        let with_env = route_config_from(
            Some(&config_table),
            env_of(&[
                ("PRAX_LLM_BASE_URL", "http://env:2"),
                ("PRAX_LLM_MODEL", "env-model"),
            ]),
        );
        assert_eq!(with_env.base_url, "http://env:2", "env beats the file");
        assert_eq!(with_env.model, "env-model", "env beats the file");
        assert_eq!(
            with_env.name, "env-model",
            "the display name follows the model"
        );

        let defaults = route_config_from(None, no_env);
        assert_eq!(
            defaults.base_url, "https://api.z.ai/api/paas/v4",
            "the GLM default applies with no file and no env"
        );
        assert_eq!(defaults.model, "glm-4.7");
        assert_eq!(defaults.api_key_env, "GLM_API_KEY");
    }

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
