//! Stack configuration: the `prax.toml` file format, its environment
//! overrides, the model route table the boot and the summarizer share,
//! and the per-directory workspace-trust read.

use std::path::{Path, PathBuf};

use prax_llm_openai_provider::routes::{RouteConfig, Routes};
use prax_mcp_manager::ServerSpec;
use prax_permission_policy::policy::{Effect, Rule};
use prax_tools::Hooks;

use crate::policy::KNOWN_MODES;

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

/// The workspace trust marker: `<workspace>/.prax/trusted`. Written by
/// the TUI's `/trust` on the operator's explicit confirmation; a
/// workspace without it boots restricted.
pub(crate) const TRUST_MARKER: &str = ".prax/trusted";

/// Whether this workspace is trusted for full-posture effects: the
/// `<workspace>/.prax/trusted` marker exists, or `PRAX_TRUST=1` marks
/// it trusted (the CI escape hatch — a batch run cannot confirm a
/// dialog). Anything else is untrusted: the boot starts restricted.
#[must_use]
pub fn workspace_trusted(workspace: &Path) -> bool {
    trusted_from(
        &workspace.join(TRUST_MARKER),
        std::env::var("PRAX_TRUST").ok().as_deref(),
    )
}

/// Pure core of [`workspace_trusted`]: the marker path and the env
/// value are handed in, so the rule is testable without a live
/// environment (the marker leg reads the filesystem at the handed
/// path only).
fn trusted_from(marker: &Path, env: Option<&str>) -> bool {
    marker.is_file() || env == Some("1")
}

/// Write the trust marker for `workspace` — `<workspace>/.prax/trusted`
/// (the `.prax` dir is created): the on-disk act of trusting, so the
/// NEXT boot reads the workspace as trusted. The TUI's `/trust` is the
/// consumer.
///
/// # Errors
///
/// The filesystem refused (a read-only workspace cannot be trusted on
/// disk) — the caller surfaces it; nothing else is touched.
pub fn write_trust_marker(workspace: &Path) -> std::io::Result<()> {
    let marker = workspace.join(TRUST_MARKER);
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&marker, "")
}

/// The `[llm] fallback_model` model id, if configured: the fallback the
/// `llm` plugin retries through when the primary route fails fatally
/// (auth refused, unknown model). Same endpoint and key environment
/// variable as the resolved primary — the failure it exists for is a
/// retired or renamed model id, not a dead endpoint. `None` = the
/// normal single-route boot; an empty string configures nothing.
#[must_use]
pub(crate) fn fallback_model() -> Option<String> {
    fallback_model_from(load_toml().as_ref())
}

/// Pure core of [`fallback_model`]: the config table is handed in, so
/// the field's presence rules are testable.
fn fallback_model_from(table: Option<&toml::Table>) -> Option<String> {
    table
        .and_then(|t| t.get("llm"))
        .and_then(|s| s.get("fallback_model"))
        .and_then(|v| v.as_str())
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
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

/// The `[policy]` section of `prax.toml`, before it lands on
/// [`FileConfig`]: the mode override, the rule rows, the command
/// allowlist.
#[derive(Default)]
struct PolicySection {
    mode: Option<String>,
    rules: Vec<Rule>,
    command_prefixes: Vec<String>,
}

/// Parse the `[policy]` section: `mode`, the `rules` rows, and
/// `allow.command_prefixes`. Every invalid entry degrades to a warning
/// plus a skip (the [`parse_toml`] warning pattern) — never a boot
/// failure.
fn policy_config_from(table: Option<&toml::Table>) -> (PolicySection, Vec<String>) {
    let mut section = PolicySection::default();
    let mut warnings = Vec::new();
    let Some(policy) = table.and_then(|t| t.get("policy")) else {
        return (section, warnings);
    };
    if let Some(mode) = policy.get("mode").and_then(toml::Value::as_str) {
        if KNOWN_MODES.contains(&mode) {
            section.mode = Some(mode.to_owned());
        } else {
            warnings.push(format!(
                "prax.toml [policy] mode = \"{mode}\" is not a known mode \
                 (known: default, permissive, plan, accept-edits); the \
                 posture default applies"
            ));
        }
    }
    if let Some(rows) = policy.get("rules").and_then(toml::Value::as_array) {
        for (index, row) in rows.iter().enumerate() {
            match rule_from_row(row) {
                Ok(rule) => section.rules.push(rule),
                Err(problem) => warnings.push(format!(
                    "prax.toml [policy] rules[{index}] is skipped: {problem}"
                )),
            }
        }
    }
    if let Some(allow) = policy.get("allow")
        && let Some(prefixes) = allow
            .get("command_prefixes")
            .and_then(toml::Value::as_array)
    {
        for value in prefixes {
            match value.as_str() {
                Some(prefix) if !prefix.is_empty() => {
                    section.command_prefixes.push(prefix.to_owned());
                }
                Some(_) => warnings.push(
                    "prax.toml [policy.allow] command_prefixes has an empty \
                     entry, which would match every command; it is skipped"
                        .to_owned(),
                ),
                None => warnings.push(
                    "prax.toml [policy.allow] command_prefixes has a \
                     non-string entry; it is skipped"
                        .to_owned(),
                ),
            }
        }
    }
    (section, warnings)
}

/// One `rules` row into a [`Rule`]. The target grammar mirrors the
/// policy engine's own: `name = "*"` is namespace-wide, and only
/// `namespace = "*"` together with `name = "*"` matches everything.
fn rule_from_row(row: &toml::Value) -> Result<Rule, String> {
    let field = |key: &str| {
        row.get(key)
            .and_then(toml::Value::as_str)
            .ok_or_else(|| format!("`{key}` must be a string"))
    };
    let namespace = field("namespace")?;
    let name = field("name")?;
    let effect = match field("effect")? {
        "allow" => Effect::Allow,
        "ask" => Effect::Ask,
        "deny" => Effect::Deny,
        other => return Err(format!("effect \"{other}\" is not one of allow/ask/deny")),
    };
    if namespace == "*" && name != "*" {
        return Err("namespace \"*\" matches every tool and only pairs with name \"*\"".to_owned());
    }
    let target = if namespace == "*" {
        "*".to_owned()
    } else {
        format!("{namespace}/{name}")
    };
    let mut rule = Rule::exact(&target, effect);
    if let Some(reason) = row.get("ask_reason") {
        let Some(reason) = reason.as_str() else {
            return Err("`ask_reason` must be a string".to_owned());
        };
        rule = rule.with_reason(reason);
    }
    Ok(rule)
}

/// The `[mcp.servers.<name>]` section of `prax.toml`, before it lands
/// on [`FileConfig`]: one stdio server spec per table key.
/// Every invalid entry degrades to a warning plus a skip (the
/// [`parse_toml`] warning pattern) — never a boot failure.
fn mcp_config_from(table: Option<&toml::Table>) -> (Vec<ServerSpec>, Vec<String>) {
    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    let Some(entries) = table
        .and_then(|t| t.get("mcp"))
        .and_then(|mcp| mcp.get("servers"))
        .and_then(toml::Value::as_table)
    else {
        return (servers, warnings);
    };
    for (name, entry) in entries {
        match server_spec_from(name, entry) {
            Ok(spec) => servers.push(spec),
            Err(problem) => warnings.push(format!(
                "prax.toml [mcp.servers] entry \"{name}\" is skipped: {problem}"
            )),
        }
    }
    (servers, warnings)
}

/// One `[mcp.servers.<name>]` row into a [`ServerSpec`].
fn server_spec_from(name: &str, entry: &toml::Value) -> Result<ServerSpec, String> {
    if name.is_empty() {
        return Err("the server name is empty".to_owned());
    }
    let command = entry
        .get("command")
        .and_then(toml::Value::as_str)
        .filter(|command| !command.is_empty())
        .ok_or("`command` must be a non-empty string")?;
    let args = match entry.get("args") {
        None => Vec::new(),
        Some(values) => values
            .as_array()
            .ok_or("`args` must be an array of strings")?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`args[{index}]` must be a string"))
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    let env = match entry.get("env") {
        None => std::collections::BTreeMap::new(),
        Some(values) => values
            .as_table()
            .ok_or("`env` must be a table of strings")?
            .iter()
            .map(|(key, value)| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .map(|value| (key.clone(), value))
                    .ok_or_else(|| format!("`env.{key}` must be a string"))
            })
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?,
    };
    Ok(ServerSpec {
        name: name.to_owned(),
        command: command.to_owned(),
        args,
        env,
    })
}

/// The `[hooks]` section of `prax.toml`, before it lands on
/// [`FileConfig`]: the pre/post dispatch shell command templates.
/// Every invalid entry degrades to a warning plus a skip (the
/// [`parse_toml`] warning pattern) — never a boot failure.
fn hooks_config_from(table: Option<&toml::Table>) -> (Hooks, Vec<String>) {
    let mut hooks = Hooks::default();
    let mut warnings = Vec::new();
    let Some(section) = table.and_then(|t| t.get("hooks")) else {
        return (hooks, warnings);
    };
    for (key, templates) in [
        ("pre_tool", &mut hooks.pre_tool),
        ("post_tool", &mut hooks.post_tool),
    ] {
        let Some(rows) = section.get(key).and_then(toml::Value::as_array) else {
            continue;
        };
        for (index, row) in rows.iter().enumerate() {
            match row.as_str() {
                Some(template) if !template.is_empty() => templates.push(template.to_owned()),
                Some(_) => warnings.push(format!(
                    "prax.toml [hooks] {key}[{index}] is an empty command, \
                     which could never succeed; it is skipped"
                )),
                None => warnings.push(format!(
                    "prax.toml [hooks] {key}[{index}] is a non-string entry; \
                     it is skipped"
                )),
            }
        }
    }
    (hooks, warnings)
}

/// The `[sandbox]` section of `prax.toml`, before it lands on
/// [`FileConfig`]: the confinement engine mode and the network
/// opt-in under it.
#[derive(Default)]
struct SandboxSection {
    /// `Some(known mode)` when the file named one, else the default.
    mode: Option<String>,
    /// `[sandbox] share_net` — the network namespace opt-in.
    share_net: bool,
}

/// Parse the `[sandbox]` section of `prax.toml`: `mode`
/// (`unconfined` | `bwrap`) and `share_net`. An unknown mode degrades
/// to a warning plus the default (the [`policy_config_from`] pattern)
/// — never a boot failure.
fn sandbox_config_from(table: Option<&toml::Table>) -> (SandboxSection, Vec<String>) {
    const KNOWN_SANDBOX_MODES: [&str; 2] = ["unconfined", "bwrap"];
    let mut section = SandboxSection::default();
    let mut warnings = Vec::new();
    let Some(sandbox) = table.and_then(|t| t.get("sandbox")) else {
        return (section, warnings);
    };
    if let Some(mode) = sandbox.get("mode").and_then(toml::Value::as_str) {
        if KNOWN_SANDBOX_MODES.contains(&mode) {
            section.mode = Some(mode.to_owned());
        } else {
            warnings.push(format!(
                "prax.toml [sandbox] mode = \"{mode}\" is not a known mode \
                 (known: unconfined, bwrap); the unconfined default applies"
            ));
        }
    }
    match sandbox.get("share_net") {
        None => {}
        Some(value) => match value.as_bool() {
            Some(share_net) => section.share_net = share_net,
            None => warnings.push(
                "prax.toml [sandbox] share_net is not a boolean; it is \
                 skipped and the network stays unshared under bwrap"
                    .to_owned(),
            ),
        },
    }
    (section, warnings)
}

/// The whole file-backed config: `[llm]`, `[server]`, `[workspace]`,
/// `[selector]`, `[policy]`, `[mcp]`, `[hooks]`, `[sandbox]` — every
/// field with a default, env where noted.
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
    /// The initial permission mode (env `PRAX_MODE` wins over
    /// `prax.toml [policy] mode`); validated against the boot's mode
    /// vocabulary at load — `None` = the posture default.
    pub mode: Option<String>,
    /// The `[policy] rules` rows (invalid ones warned and skipped at
    /// load), layered before the mode's own rules. Applied only when
    /// the boot's workspace is TRUSTED — an untrusted boot withholds
    /// them until /trust (the load keeps parsing; the boot gates).
    pub policy_rules: Vec<Rule>,
    /// The `[policy.allow] command_prefixes` allowlist (invalid entries
    /// warned and skipped at load).
    pub command_prefixes: Vec<String>,
    /// The `[mcp.servers.<name>]` stdio server specs (invalid entries
    /// warned and skipped at load); empty = the zero-server boot.
    /// Spawned only when the boot's workspace is TRUSTED — an
    /// untrusted boot spawns nothing from the file.
    pub mcp_servers: Vec<ServerSpec>,
    /// The `[sandbox] mode` confinement engine: `"unconfined"` (the
    /// default) or `"bwrap"`. Unknown names are warned and skipped at
    /// load, so this is always a known mode name.
    pub sandbox_mode: String,
    /// The `[sandbox] share_net` opt-in: keep the network namespace
    /// shared with the host under `bwrap` mode (ignored otherwise).
    pub sandbox_share_net: bool,
    /// The `[hooks]` shell command templates around every dispatch
    /// (invalid entries warned and skipped at load); empty = the
    /// hook-less boot. Attached only when the boot's workspace is
    /// TRUSTED — an untrusted boot attaches nothing from the file.
    pub hooks: Hooks,
}

impl std::fmt::Debug for FileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a secret: its presence is diagnosable, its value
        // is not printed — the same rule `StackConfig` follows. The
        // server env values are the same class of secret, so only the
        // server names show here.
        f.debug_struct("FileConfig")
            .field("port", &self.port)
            .field("token", &self.token.is_some())
            .field("workspace", &self.workspace)
            .field("data_dir", &self.data_dir)
            .field("selector", &self.selector)
            .field("mode", &self.mode)
            .field("policy_rules", &self.policy_rules.len())
            .field("command_prefixes", &self.command_prefixes.len())
            .field(
                "mcp_servers",
                &self
                    .mcp_servers
                    .iter()
                    .map(|spec| spec.name.clone())
                    .collect::<Vec<_>>(),
            )
            .field("sandbox_mode", &self.sandbox_mode)
            .field("sandbox_share_net", &self.sandbox_share_net)
            .field("pre_tool_hooks", &self.hooks.pre_tool.len())
            .field("post_tool_hooks", &self.hooks.post_tool.len())
            .finish()
    }
}

/// Read `prax.toml` + env overrides into a [`FileConfig`].
///
/// This PARSES the file — it does not decide what applies. The
/// file-derived knobs ([`FileConfig::policy_rules`],
/// [`FileConfig::mcp_servers`], [`FileConfig::hooks`]) reach a boot
/// only through the trust gate: a caller boots them via
/// [`crate::PolicyConfig`] with `trusted` from
/// [`workspace_trusted`], and an untrusted boot withholds them
/// wholesale (restricted posture, nothing spawns, nothing attaches)
/// until the operator trusts — the boot builder is the enforcement
/// point, and the raw rows still ride the mode composition so a
/// post-trust switch reloads them.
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
    let (policy, policy_warnings) = policy_config_from(table);
    warnings.extend(policy_warnings);
    let (mcp_servers, mcp_warnings) = mcp_config_from(table);
    warnings.extend(mcp_warnings);
    let (hooks, hooks_warnings) = hooks_config_from(table);
    warnings.extend(hooks_warnings);
    let (sandbox, sandbox_warnings) = sandbox_config_from(table);
    warnings.extend(sandbox_warnings);
    // `PRAX_MODE` beats the file's `[policy] mode`; an unknown name —
    // from either source — warns and falls back to the posture default.
    let mode = match env("PRAX_MODE").or_else(|| policy.mode.clone()) {
        Some(mode) if KNOWN_MODES.contains(&mode.as_str()) => Some(mode),
        Some(mode) => {
            warnings.push(format!(
                "PRAX_MODE / prax.toml [policy] mode = \"{mode}\" is not a \
                 known mode (known: default, permissive, plan, accept-edits); \
                 the posture default applies"
            ));
            None
        }
        None => None,
    };
    (
        FileConfig {
            port,
            token,
            workspace,
            data_dir,
            selector,
            mode,
            policy_rules: policy.rules,
            command_prefixes: policy.command_prefixes,
            mcp_servers,
            sandbox_mode: sandbox.mode.unwrap_or_else(|| "unconfined".to_owned()),
            sandbox_share_net: sandbox.share_net,
            hooks,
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

    /// RED (pd3): `[llm] fallback_model` did not parse at all. The
    /// fallback model id loads verbatim beside the route fields; an
    /// absent `[llm]` or a missing/empty `fallback_model` configures
    /// no fallback (the normal single-route boot).
    #[test]
    fn fallback_model_parses_from_the_llm_section() {
        let config_table = table(
            "[llm]\nbase_url = \"http://file:1\"\nmodel = \"glm-4.7\"\n\
             fallback_model = \"glm-4.6\"\n",
        );
        assert_eq!(
            fallback_model_from(Some(&config_table)).as_deref(),
            Some("glm-4.6"),
            "the configured fallback model id loads verbatim"
        );

        let no_field = table("[llm]\nmodel = \"glm-4.7\"\n");
        assert_eq!(
            fallback_model_from(Some(&no_field)),
            None,
            "no fallback_model key is the normal single-route boot"
        );
        let empty_field = table("[llm]\nfallback_model = \"\"\n");
        assert_eq!(
            fallback_model_from(Some(&empty_field)),
            None,
            "an empty fallback model id configures nothing"
        );
        assert_eq!(
            fallback_model_from(None),
            None,
            "absent config, no fallback"
        );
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
            mode: None,
            policy_rules: Vec::new(),
            command_prefixes: Vec::new(),
            mcp_servers: Vec::new(),
            hooks: Hooks::default(),
            sandbox_mode: "unconfined".to_owned(),
            sandbox_share_net: false,
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("token: true"), "{rendered}");
        assert!(
            !rendered.contains("top-secret-bearer"),
            "the bearer leaked through Debug: {rendered}"
        );
    }

    /// RED (p0a): `[policy]` rules did not parse at all. An invalid
    /// rule (here: an unknown effect) warns and is SKIPPED — the valid
    /// rows around it still load — and a namespace-wildcard row with a
    /// named tool is refused for what it is.
    #[test]
    fn invalid_config_rule_warns_and_skips() {
        let config_table = table(
            "[policy]\nrules = [\n  { namespace = \"builtin\", name = \"view\", \
             effect = \"maybe\" },\n  { namespace = \"builtin\", name = \"run\", \
             effect = \"deny\", ask_reason = \"operator: no shells\" },\n]\n",
        );
        let (config, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(
            config.policy_rules.len(),
            1,
            "the invalid rule is skipped, the valid one loads: {:?}",
            config.policy_rules
        );
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        let warning = warnings.first().map(String::as_str).unwrap_or_default();
        assert!(
            warning.contains("rules[0]") && warning.contains("maybe"),
            "the warning names the row and the problem: {warning}"
        );
        let rule = &config.policy_rules[0];
        assert_eq!(rule.target, "builtin/run");
        assert_eq!(rule.effect, Effect::Deny);
        assert_eq!(rule.reason.as_deref(), Some("operator: no shells"));

        let (wild, warnings) = load_config_from(
            Some(&table(
                "[policy]\nrules = [{ namespace = \"*\", name = \"run\", \
                 effect = \"deny\" }]\n",
            )),
            no_env,
            || PathBuf::from("/cwd"),
        );
        assert!(
            wild.policy_rules.is_empty(),
            "namespace \"*\" only pairs with name \"*\""
        );
        assert!(
            warnings.iter().any(|warning| warning.contains("rules[0]")),
            "the wildcard misuse names its row: {warnings:?}"
        );
    }

    /// The initial mode: the file applies, `PRAX_MODE` beats the file,
    /// an unknown name (from either source) warns and degrades to the
    /// posture default, and an absent section warns nothing.
    #[test]
    fn policy_mode_env_beats_file_and_validates() {
        let config_table = table("[policy]\nmode = \"plan\"\n");
        let (file_only, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(file_only.mode.as_deref(), Some("plan"));
        assert!(
            warnings.is_empty(),
            "a known mode warns nothing: {warnings:?}"
        );

        let (with_env, _) = load_config_from(
            Some(&config_table),
            env_of(&[("PRAX_MODE", "accept-edits")]),
            || PathBuf::from("/cwd"),
        );
        assert_eq!(
            with_env.mode.as_deref(),
            Some("accept-edits"),
            "env beats the file for the mode"
        );

        let (unknown, warnings) = load_config_from(
            Some(&config_table),
            env_of(&[("PRAX_MODE", "yolo")]),
            || PathBuf::from("/cwd"),
        );
        assert_eq!(
            unknown.mode, None,
            "an unknown mode degrades to the posture default"
        );
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        assert!(warnings[0].contains("yolo"), "{warnings:?}");

        let (file_unknown, warnings) =
            load_config_from(Some(&table("[policy]\nmode = \"chaos\"\n")), no_env, || {
                PathBuf::from("/cwd")
            });
        assert_eq!(file_unknown.mode, None);
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        assert!(warnings[0].contains("chaos"), "{warnings:?}");

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"));
        assert_eq!(
            absent.mode, None,
            "no mode configured: the boot picks the posture default"
        );
        assert!(
            warnings.is_empty(),
            "an absent [policy] warns nothing: {warnings:?}"
        );
    }

    /// The command-prefix allowlist parses verbatim strings; a
    /// non-string entry and an empty entry (which would match every
    /// command) warn and are skipped.
    #[test]
    fn policy_allow_command_prefixes_parse() {
        let config_table =
            table("[policy.allow]\ncommand_prefixes = [\"git \", \"cargo \", 42, \"\"]\n");
        let (config, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(
            config.command_prefixes,
            vec!["git ".to_owned(), "cargo ".to_owned()],
            "only non-empty string prefixes load"
        );
        assert_eq!(
            warnings.len(),
            2,
            "the non-string and the empty entry warn: {warnings:?}"
        );
    }

    /// RED (p0a): `[mcp.servers]` did not parse at all. A valid
    /// stdio entry (command, args, env) loads into the boot's server
    /// list; an invalid entry warns and is SKIPPED (the policy-rule
    /// pattern — one bad server never hides the rest); an absent
    /// section warns nothing.
    #[test]
    fn mcp_servers_parse_and_invalid_entries_warn_and_skip() {
        let config_table = table(
            "[mcp.servers.demo]\ncommand = \"demo-server\"\nargs = [\"--fast\", \"--port 9\"]\n\
             [mcp.servers.demo.env]\nTOKEN = \"t\"\n\n[mcp.servers.broken]\nargs = [\"no command\"]\n\n\
             [mcp.servers.\"bad-arg\"]\ncommand = \"x\"\nargs = [\"fine\", 7]\n",
        );
        let (config, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(
            config.mcp_servers.len(),
            1,
            "the valid entry loads, the invalid ones are skipped: {:?}",
            config.mcp_servers
        );
        let spec = &config.mcp_servers[0];
        assert_eq!(spec.name, "demo");
        assert_eq!(spec.command, "demo-server");
        assert_eq!(spec.args, vec!["--fast".to_owned(), "--port 9".to_owned()]);
        assert_eq!(spec.env.get("TOKEN").map(String::as_str), Some("t"));
        assert_eq!(
            warnings.len(),
            2,
            "each invalid entry warns once: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| warning.contains("[mcp.servers]")),
            "the warnings name the section: {warnings:?}"
        );

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"));
        assert!(
            absent.mcp_servers.is_empty(),
            "no [mcp] section is the normal zero-server config"
        );
        assert!(
            warnings.is_empty(),
            "an absent [mcp] section warns nothing: {warnings:?}"
        );
    }

    /// RED (pc4-hooks): `[hooks]` did not parse at all. Valid
    /// pre/post templates load verbatim; a non-string entry and an
    /// empty entry (which could never succeed) warn and are SKIPPED —
    /// the policy-rule pattern, one bad row never hides the rest; an
    /// absent section is the normal hook-less boot and warns nothing.
    #[test]
    fn hooks_section_parses_and_invalid_entries_warn_and_skip() {
        let config_table = table(
            "[hooks]\npre_tool = [\"echo before {tool}\", 42, \"\"]\n\
             post_tool = [\"logger {session} {args_json}\"]\n",
        );
        let (config, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(
            config.hooks.pre_tool,
            vec!["echo before {tool}".to_owned()],
            "the valid template loads, the invalid ones are skipped: {:?}",
            config.hooks.pre_tool
        );
        assert_eq!(
            config.hooks.post_tool,
            vec!["logger {session} {args_json}".to_owned()],
            "the post_tool templates load verbatim"
        );
        assert_eq!(
            warnings.len(),
            2,
            "the non-string and the empty entry warn: {warnings:?}"
        );
        assert!(
            warnings.iter().all(|warning| warning.contains("[hooks]")),
            "the warnings name the section: {warnings:?}"
        );

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"));
        assert!(
            absent.hooks.is_empty(),
            "no [hooks] section is the normal hook-less boot"
        );
        assert!(
            warnings.is_empty(),
            "an absent [hooks] section warns nothing: {warnings:?}"
        );
    }

    /// RED (pd6-trust): the workspace trust marker did not exist. The
    /// rule, pure and on the filesystem: a `.prax/trusted` marker or
    /// `PRAX_TRUST=1` marks the workspace trusted; anything else —
    /// including any other env value — is untrusted.
    #[test]
    fn workspace_trust_reads_the_marker_and_the_ci_env() {
        // The pure leg: a path that exists as a regular file only in
        // the last assert; every env shape rides the absent-marker
        // path, so `None` env is the untrusted default.
        let absent_marker = std::env::temp_dir().join("prax-trust-test-absent-marker");
        let _ = std::fs::remove_file(&absent_marker);
        assert!(
            !trusted_from(&absent_marker, None),
            "no marker, no env: untrusted (the restricted boot)"
        );
        assert!(
            trusted_from(&absent_marker, Some("1")),
            "PRAX_TRUST=1 is the CI escape hatch"
        );
        assert!(
            !trusted_from(&absent_marker, Some("0")),
            "only the exact value 1 marks trusted"
        );
        assert!(
            !trusted_from(&absent_marker, Some("yes")),
            "any other value is untrusted, not truthy-parsed"
        );
        std::fs::write(&absent_marker, "").expect("the pure-leg marker file");
        assert!(
            trusted_from(&absent_marker, None),
            "the marker alone marks trusted"
        );
        let _ = std::fs::remove_file(&absent_marker);

        // The filesystem journey: the marker path is
        // `<workspace>/.prax/trusted`, a regular file.
        let root = std::env::temp_dir().join(format!("prax-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).expect("workspace dir");
        let old_env = std::env::var("PRAX_TRUST").ok();
        // SAFETY: this is the only test in this binary that touches
        // PRAX_TRUST, so no concurrent reader races the change; this
        // test restores the value before returning (the approval-TTL
        // override pattern).
        unsafe { std::env::remove_var("PRAX_TRUST") };
        assert!(
            !workspace_trusted(&ws),
            "a workspace without the marker is untrusted"
        );
        std::fs::create_dir_all(ws.join(".prax")).expect("the .prax dir");
        std::fs::write(ws.join(".prax/trusted"), "").expect("the marker");
        assert!(
            workspace_trusted(&ws),
            "the written marker marks the workspace trusted"
        );
        match old_env {
            Some(value) => {
                // SAFETY: this is the only test in this binary that
                // touches PRAX_TRUST, and it is restoring the pre-test
                // value it saved above.
                unsafe { std::env::set_var("PRAX_TRUST", value) };
            }
            None => {
                // SAFETY: this is the only test in this binary that
                // touches PRAX_TRUST, and the value was absent before
                // the test ran.
                unsafe { std::env::remove_var("PRAX_TRUST") };
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// RED (pc3): `[sandbox]` did not parse at all. `mode = "bwrap"`
    /// with `share_net = true` loads; an unknown mode warns and
    /// degrades to the unconfined default; a non-bool `share_net` warns
    /// and keeps the default; an absent section warns nothing.
    #[test]
    fn sandbox_section_parses_and_unknown_mode_warns() {
        let config_table = table("[sandbox]\nmode = \"bwrap\"\nshare_net = true\n");
        let (file_only, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"));
        assert_eq!(file_only.sandbox_mode, "bwrap");
        assert!(file_only.sandbox_share_net, "share_net opt-in loads");
        assert!(
            warnings.is_empty(),
            "a known mode warns nothing: {warnings:?}"
        );

        let (unknown, warnings) =
            load_config_from(Some(&table("[sandbox]\nmode = \"jail\"\n")), no_env, || {
                PathBuf::from("/cwd")
            });
        assert_eq!(
            unknown.sandbox_mode, "unconfined",
            "an unknown mode degrades to the unconfined default"
        );
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        assert!(
            warnings[0].contains("jail") && warnings[0].contains("bwrap"),
            "the warning names the mode and the vocabulary: {warnings:?}"
        );

        let (bad_bool, warnings) = load_config_from(
            Some(&table("[sandbox]\nshare_net = \"yes\"\n")),
            no_env,
            || PathBuf::from("/cwd"),
        );
        assert!(!bad_bool.sandbox_share_net, "the non-bool is skipped");
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        assert!(warnings[0].contains("share_net"), "{warnings:?}");

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"));
        assert_eq!(absent.sandbox_mode, "unconfined", "the default mode");
        assert!(!absent.sandbox_share_net, "the default keeps the net in");
        assert!(
            warnings.is_empty(),
            "an absent [sandbox] warns nothing: {warnings:?}"
        );
    }
}
