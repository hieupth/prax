//! Stack configuration: the `prax.toml` file format, its environment
//! overrides, the model route table the boot and the summarizer share,
//! and the per-directory workspace-trust read.

use std::ffi::OsString;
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

/// The operator-level trust store's file name, under the config home's
/// `prax/` directory.
const TRUST_STORE_FILE: &str = "trusted.toml";

/// One operator-level trust store on disk: the CANONICALIZED launch
/// directories the operator has trusted, sorted and deduplicated —
/// human-editable. The record lives OUTSIDE every workspace on
/// purpose (fx1-trust-store): a file inside the tree the gate
/// distrusts is itself shippable by a hostile repo, which would
/// make the gate self-defeating.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TrustStore {
    #[serde(default)]
    trusted: Vec<String>,
}

/// The trust store path under `config_home` — `${config_home}/prax/
/// trusted.toml`. `None` resolves the operator's default config home
/// via [`operator_config_home`]: that one env read is the function's
/// only non-pure step, confined to the `None` arm — every test hands
/// an explicit path and touches no environment. With no configuration
/// home there is NO store (`None`): the reader trusts nothing and the
/// trust lift has no target to write (A-F1 — the old cwd fallback
/// resolved the store INSIDE the launch directory).
#[must_use]
pub fn trust_store_path(config_home: Option<&Path>) -> Option<PathBuf> {
    match config_home {
        Some(home) => Some(home.join("prax").join(TRUST_STORE_FILE)),
        None => operator_config_home().map(|home| home.join("prax").join(TRUST_STORE_FILE)),
    }
}

/// Pure core of [`operator_config_home`]: the `XDG_CONFIG_HOME` and
/// `HOME` values are handed in, so the rule is testable without a
/// live environment. `XDG_CONFIG_HOME` set and non-empty wins; else a
/// non-empty `HOME` yields `$HOME/.config`; an EMPTY value counts as
/// unset. With neither set there is NO configuration home — `None`,
/// never the process cwd: a store under the cwd sits inside the very
/// launch directory the trust gate is judging, so a workspace could
/// ship its own proof of trust (A-F1).
fn config_home(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(xdg) = xdg.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    home.filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

/// The operator's config home: `XDG_CONFIG_HOME` when set and
/// non-empty, else `$HOME/.config`, else `None` — a boot without a
/// configuration home has NO operator-level store (see
/// [`trust_store_path`]: the reader fails closed, the writer refuses).
fn operator_config_home() -> Option<PathBuf> {
    config_home(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Read the trust store at `store`: the trusted-directory list, or
/// `None` when the file is absent, unreadable, or not valid TOML — a
/// store that cannot be understood trusts NOTHING (fail closed).
fn read_trust_store(store: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(store).ok()?;
    let parsed: TrustStore = toml::from_str(&text).ok()?;
    Some(parsed.trusted)
}

/// Whether `launch_dir` is trusted: the operator-level store at
/// `store` lists the directory's CANONICAL path (so a symlinked alias
/// of a trusted directory resolves to the same key — the trust record
/// is keyed on the real directory, never on the path spelled), or
/// `prax_trust` is the exact CI escape value `"1"`. Nothing inside the
/// workspace is consulted.
#[must_use]
pub fn is_trusted(store: &Path, launch_dir: &Path) -> bool {
    let Ok(key) = std::fs::canonicalize(launch_dir) else {
        return false;
    };
    read_trust_store(store)
        .is_some_and(|entries| entries.iter().any(|entry| Path::new(entry) == key))
}

/// Pure core of [`workspace_trusted`]: the store path (`None` — no
/// configuration home, no operator store), the launch directory, and
/// the CI env value are handed in, so the rule is testable without a
/// live environment.
#[must_use]
pub fn trusted_from(store: Option<&Path>, launch_dir: &Path, prax_trust: Option<&str>) -> bool {
    prax_trust == Some("1") || store.is_some_and(|store| is_trusted(store, launch_dir))
}

/// Whether this LAUNCH directory is trusted for full-posture effects:
/// the operator-level trust store (see [`trust_store_path`]) lists it,
/// or `PRAX_TRUST=1` marks it trusted (the CI escape hatch — a batch
/// run cannot confirm a dialog). Without a configuration home there is
/// no store and NOTHING is trusted — fail closed; only the explicit
/// `PRAX_TRUST=1` opt-in lifts the boot (A-F1). Anything else is
/// untrusted: the boot starts restricted. The caller passes the
/// directory `prax.toml` was loaded from — NEVER a root read out of
/// that file (fx1: the gated file must not choose the trust key).
#[must_use]
pub fn workspace_trusted(launch_dir: &Path) -> bool {
    trusted_from(
        trust_store_path(None).as_deref(),
        launch_dir,
        std::env::var("PRAX_TRUST").ok().as_deref(),
    )
}

/// Record `launch_dir` as trusted in the operator-level store at
/// `store`: the directory's canonical path is added to the sorted,
/// deduplicated `trusted` list and the file is rewritten through a
/// pid-unique sibling staging file + rename, with the whole
/// read-modify-write serialized against concurrent prax processes by an
/// exclusive `flock` on the store file (kernel-released if a writer
/// dies). Without the lock, two processes trusting two different
/// directories could interleave so one was silently never persisted
/// although its `/trust` returned Ok — the next boot there fails
/// closed. The on-disk act of trusting, so the NEXT boot reads the
/// directory as trusted. The TUI's `/trust` is the consumer.
///
/// # Errors
///
/// The filesystem refused — the launch directory does not resolve
/// (canonicalize), the store's parent cannot be created, the store lock
/// is unavailable, or the write/rename failed (a read-only config home
/// cannot record trust). The caller surfaces it and the session stays
/// restricted.
pub fn write_trust(store: &Path, launch_dir: &Path) -> std::io::Result<()> {
    let key = std::fs::canonicalize(launch_dir)?.display().to_string();
    if let Some(parent) = store.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // The locked critical section covers the read, the merge, and the
    // rename: a concurrent writer either waits for this flock or is
    // waited on by it, so its entries are never overwritten away. The
    // lock lives on the file at the store PATH — a writer that races a
    // rename re-opens whatever path the previous rename landed, so the
    // chain of files, not one inode, carries the exclusion.
    let store_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // The descriptor exists to carry the flock — the content write
        // goes through the staging file, so opening the existing store
        // must never truncate it.
        .truncate(false)
        .open(store)?;
    let _lock = nix::fcntl::Flock::lock(store_file, nix::fcntl::FlockArg::LockExclusive)
        .map_err(|(_, error)| std::io::Error::from(error))?;
    let mut entries = read_trust_store(store).unwrap_or_default();
    if !entries.contains(&key) {
        entries.push(key);
    }
    entries.sort();
    entries.dedup();
    let text = toml::to_string(&TrustStore { trusted: entries })
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    // The staging name is pid-unique: a fixed `trusted.toml.tmp` let two
    // processes' staging writes share one name, and the second rename
    // failed outright once the first had consumed the file.
    let tmp = store.with_extension(format!(
        "toml.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, store)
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
/// `allow.command_prefixes`. Non-security invalid entries degrade to a
/// warning plus a skip (the [`parse_toml`] warning pattern); the
/// security-posture entries — an unknown `mode`, an invalid `rules`
/// row — REFUSE the load. The degrade direction for those is the
/// dangerous one: a mistyped `mode = "Plan"` would silently boot the
/// posture default (permissive headless) where the operator asked for
/// read-only plan, and a skipped deny row lets the write it was
/// denying run.
///
/// # Errors
///
/// An unknown or non-string `mode`, or an invalid `rules` row — the
/// error names the file, the key or row, and the accepted values.
fn policy_config_from(table: Option<&toml::Table>) -> Result<(PolicySection, Vec<String>), String> {
    let mut section = PolicySection::default();
    let mut warnings = Vec::new();
    let Some(policy) = table.and_then(|t| t.get("policy")) else {
        return Ok((section, warnings));
    };
    if let Some(mode) = policy.get("mode") {
        match mode.as_str() {
            Some(mode) if KNOWN_MODES.contains(&mode) => section.mode = Some(mode.to_owned()),
            Some(mode) => return Err(unknown_mode_error("prax.toml [policy] mode", mode)),
            None => {
                return Err(format!(
                    "prax.toml [policy] mode must be a string (accepted: \
                     {}) — refusing the boot rather than degrading the \
                     security posture",
                    KNOWN_MODES.join(", ")
                ));
            }
        }
    }
    if let Some(rows) = policy.get("rules").and_then(toml::Value::as_array) {
        for (index, row) in rows.iter().enumerate() {
            match rule_from_row(row) {
                Ok(rule) => section.rules.push(rule),
                Err(problem) => {
                    return Err(format!(
                        "prax.toml [policy] rules[{index}] is invalid: \
                         {problem} — refusing the boot rather than \
                         skipping a security row (fix or remove the row)"
                    ));
                }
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
    Ok((section, warnings))
}

/// The refusal for a mode string outside [`KNOWN_MODES`]: names the
/// source key, the operator's value, and the accepted values — the
/// mode IS the security posture, so this fails the load closed
/// instead of degrading to the posture default.
fn unknown_mode_error(source: &str, mode: &str) -> String {
    format!(
        "{source} = \"{mode}\" is not a known mode (accepted: {}) — \
         refusing the boot rather than degrading the security posture",
        KNOWN_MODES.join(", ")
    )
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
    let inherit_env = match entry.get("inherit_env") {
        None => false,
        Some(value) => value.as_bool().ok_or("`inherit_env` must be a boolean")?,
    };
    Ok(ServerSpec {
        name: name.to_owned(),
        command: command.to_owned(),
        args,
        env,
        inherit_env,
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
/// `[policy]`, `[mcp]`, `[hooks]`, `[sandbox]` — every field with a
/// default, env where noted. A legacy `[selector]` section is ignored
/// with a warning (the step selector was removed).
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
///
/// # Errors
///
/// A security-posture typo the load refuses rather than degrades:
/// an unknown permission mode (file or `PRAX_MODE`) or an invalid
/// `[policy] rules` row — the operator asked for a posture the load
/// cannot honor, and the dangerous direction is fail-open.
pub fn load_config() -> Result<FileConfig, String> {
    load_config_at(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// [`load_config`], the file read from `root` instead of the process
/// cwd — the form the TUI boots through: it reads the operator's file
/// from the workspace root it boots over (the same contract, the same
/// loader the CLI uses; only where the file lives is parameterized, so
/// a boot over an arbitrary root is testable). Everything else — the
/// parse-degrades-to-defaults-with-a-warning rule, the env overrides,
/// the security-posture refusal, the trust-gate contract — is
/// [`load_config`]'s, verbatim.
///
/// # Errors
///
/// As [`load_config`].
#[expect(
    clippy::print_stderr,
    reason = "config problems are operator-facing and belong on stderr"
)]
pub fn load_config_at(root: &Path) -> Result<FileConfig, String> {
    let text = std::fs::read_to_string(root.join("prax.toml")).ok();
    let (table, parse_warnings) = parse_toml(text.as_deref());
    let loaded = load_config_from(
        table.as_ref(),
        |name| std::env::var(name).ok(),
        || root.to_path_buf(),
    );
    let (config, warnings) = loaded?;
    for warning in parse_warnings.into_iter().chain(warnings) {
        eprintln!("prax: warning: {warning}");
    }
    Ok(config)
}

/// Pure core of [`load_config`]: the file table, the env lookup, and
/// the cwd fallback are handed in, so precedence (env beats file beats
/// default) is testable. The workspace falls back to `cwd()` only when
/// neither env nor file names one. Warnings (a legacy `[selector]`
/// section) come back to the caller instead of going to stderr, so
/// the wrapper owns all output.
///
/// # Errors
///
/// The refused security-posture entries — an unknown permission mode
/// or an invalid `[policy] rules` row — as a human-readable error
/// naming the file, the key or row, and the accepted values. Every
/// non-security typo keeps the warn-and-skip contract.
fn load_config_from(
    table: Option<&toml::Table>,
    env: impl Fn(&str) -> Option<String>,
    cwd: impl FnOnce() -> PathBuf,
) -> Result<(FileConfig, Vec<String>), String> {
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
    // The step selector was removed (one engine, no real
    // configuration ever used it): a legacy `[selector]` section is
    // ignored with a warning, never a broken boot — the same
    // warn-and-skip contract the other non-security sections follow.
    if section("selector").is_some() {
        warnings.push(
            "prax.toml [selector] is ignored: the step selector was \
             removed; every step advertises the full tool set"
                .to_owned(),
        );
    }
    let (policy, policy_warnings) = policy_config_from(table)?;
    warnings.extend(policy_warnings);
    let (mcp_servers, mcp_warnings) = mcp_config_from(table);
    warnings.extend(mcp_warnings);
    let (hooks, hooks_warnings) = hooks_config_from(table);
    warnings.extend(hooks_warnings);
    let (sandbox, sandbox_warnings) = sandbox_config_from(table);
    warnings.extend(sandbox_warnings);
    // `PRAX_MODE` beats the file's `[policy] mode` (which
    // `policy_config_from` has already validated). An unknown env name
    // REFUSES — the mode is the security posture, and degrading to the
    // posture default would fail the operator's intent open.
    let mode = match env("PRAX_MODE") {
        Some(mode) if KNOWN_MODES.contains(&mode.as_str()) => Some(mode),
        Some(mode) => return Err(unknown_mode_error("PRAX_MODE", &mode)),
        None => policy.mode,
    };
    Ok((
        FileConfig {
            port,
            token,
            workspace,
            data_dir,
            mode,
            policy_rules: policy.rules,
            command_prefixes: policy.command_prefixes,
            mcp_servers,
            sandbox_mode: sandbox.mode.unwrap_or_else(|| "unconfined".to_owned()),
            sandbox_share_net: sandbox.share_net,
            hooks,
        },
        warnings,
    ))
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
             root = \"/ws\"\ndata_dir = \"/data\"\n",
        );
        let (file_only, warnings) = load_config_from(Some(&config_table), no_env, || {
            PathBuf::from("/cwd-fallback")
        })
        .expect("the test config loads");
        assert_eq!(file_only.port, 8000, "the file port applies without env");
        assert_eq!(
            file_only.token.as_deref(),
            Some("file-token"),
            "the file token applies without env"
        );
        assert_eq!(file_only.workspace, PathBuf::from("/ws"));
        assert_eq!(file_only.data_dir, PathBuf::from("/data"));
        assert!(
            warnings.is_empty(),
            "a plain config warns nothing: {warnings:?}"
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
        )
        .expect("the test config loads");
        assert_eq!(with_env.port, 9999, "env beats the file for port");
        assert_eq!(
            with_env.token.as_deref(),
            Some("env-token"),
            "env beats the file for token"
        );
        assert_eq!(with_env.workspace, PathBuf::from("/env-ws"));
        assert_eq!(with_env.data_dir, PathBuf::from("/env-data"));

        // Neither file nor env: the defaults, and the workspace falls
        // back to the handed-in cwd.
        let (defaults, warnings) =
            load_config_from(None, no_env, || PathBuf::from("/cwd-fallback"))
                .expect("the test config loads");
        assert_eq!(defaults.port, 7481, "the default port applies");
        assert_eq!(defaults.token, None, "no token without file or env");
        assert_eq!(
            defaults.workspace,
            PathBuf::from("/cwd-fallback"),
            "the workspace falls back to the handed-in cwd"
        );
        assert_eq!(defaults.data_dir, PathBuf::from("/tmp/prax-data"));
        assert!(warnings.is_empty(), "an absent config warns nothing");
    }

    /// Compatibility: the step selector was removed, so a legacy
    /// `[selector]` section must never break the boot — it is ignored
    /// with exactly one warning that says the selector is gone and the
    /// full tool set is advertised. Whatever `engine` names (the old
    /// known value or anything else), the treatment is the same.
    #[test]
    fn a_legacy_selector_section_is_ignored_with_a_warning() {
        for config_table in [
            table("[selector]\nengine = \"heuristic\"\n"),
            table("[selector]\nengine = \"oracle\"\n"),
        ] {
            let (_, warnings) =
                load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                    .expect("a legacy [selector] section never refuses the boot");
            assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
            let warning = warnings.first().map(String::as_str).unwrap_or_default();
            assert!(
                warning.contains("[selector]")
                    && warning.contains("removed")
                    && warning.contains("full tool set"),
                "the warning names the section, the removal, and the \
                 full-set behavior: {warning}"
            );
        }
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

    /// RED (fx1-fail-closed, live-probed): a deny row with
    /// `effect = "block"` was WARNED about and SKIPPED — so the write
    /// the operator meant to deny ran. A rule row IS the security
    /// posture: an invalid row must refuse the load, naming the file,
    /// the row, and the accepted effects.
    #[test]
    fn invalid_rule_row_refuses_the_boot_naming_the_row() {
        let refused = load_config_from(
            Some(&table(
                "[policy]\nrules = [\n  { namespace = \"builtin\", name = \"view\", \
                 effect = \"maybe\" },\n  { namespace = \"builtin\", name = \"run\", \
                 effect = \"deny\", ask_reason = \"operator: no shells\" },\n]\n",
            )),
            no_env,
            || PathBuf::from("/cwd"),
        );
        let error = refused.expect_err("an invalid rule row must refuse the load");
        assert!(
            error.contains("prax.toml") && error.contains("[policy]"),
            "the refusal names the file and section: {error}"
        );
        assert!(
            error.contains("rules[0]"),
            "the refusal names the offending row: {error}"
        );
        assert!(
            error.contains("maybe") && error.contains("allow/ask/deny"),
            "the refusal quotes the bad value and the accepted ones: {error}"
        );

        // The namespace-wildcard misuse (namespace "*" with a named
        // tool) is an invalid row of the same security kind.
        let error = load_config_from(
            Some(&table(
                "[policy]\nrules = [{ namespace = \"*\", name = \"run\", \
                 effect = \"deny\" }]\n",
            )),
            no_env,
            || PathBuf::from("/cwd"),
        )
        .expect_err("the wildcard misuse must refuse the load");
        assert!(
            error.contains("rules[0]"),
            "the wildcard refusal names its row: {error}"
        );

        // Valid rows still load verbatim.
        let (config, warnings) = load_config_from(
            Some(&table(
                "[policy]\nrules = [{ namespace = \"builtin\", name = \"run\", \
                 effect = \"deny\", ask_reason = \"operator: no shells\" }]\n",
            )),
            no_env,
            || PathBuf::from("/cwd"),
        )
        .expect("valid rows load");
        assert!(
            warnings.is_empty(),
            "valid rule rows warn nothing: {warnings:?}"
        );
        assert_eq!(config.policy_rules.len(), 1);
        assert_eq!(config.policy_rules[0].target, "builtin/run");
        assert_eq!(config.policy_rules[0].effect, Effect::Deny);
        assert_eq!(
            config.policy_rules[0].reason.as_deref(),
            Some("operator: no shells")
        );
    }

    /// The initial mode: the file applies and `PRAX_MODE` beats the
    /// file — among the KNOWN names. An absent section warns nothing.
    #[test]
    fn policy_mode_env_beats_file() {
        let config_table = table("[policy]\nmode = \"plan\"\n");
        let (file_only, warnings) =
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                .expect("a known mode loads");
        assert_eq!(file_only.mode.as_deref(), Some("plan"));
        assert!(
            warnings.is_empty(),
            "a known mode warns nothing: {warnings:?}"
        );

        let (with_env, _) = load_config_from(
            Some(&config_table),
            env_of(&[("PRAX_MODE", "accept-edits")]),
            || PathBuf::from("/cwd"),
        )
        .expect("a known env mode loads");
        assert_eq!(
            with_env.mode.as_deref(),
            Some("accept-edits"),
            "env beats the file for the mode"
        );

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"))
            .expect("no mode configured loads");
        assert_eq!(
            absent.mode, None,
            "no mode configured: the boot picks the posture default"
        );
        assert!(
            warnings.is_empty(),
            "an absent [policy] warns nothing: {warnings:?}"
        );
    }

    /// RED (fx1-fail-closed, live-probed): `mode = "Plan"` (wrong case,
    /// file or `PRAX_MODE`) warned and degraded to the posture default —
    /// permissive headless — where the operator asked for read-only
    /// plan. The mode string IS the security posture: an unknown name
    /// must refuse the load, naming its source and the accepted values.
    #[test]
    fn unknown_mode_refuses_the_boot() {
        let file_table = table("[policy]\nmode = \"Plan\"\n");
        let error = load_config_from(Some(&file_table), no_env, || PathBuf::from("/cwd"))
            .expect_err("an unknown file mode must refuse the load");
        assert!(
            error.contains("prax.toml") && error.contains("[policy] mode"),
            "the refusal names the file and the key: {error}"
        );
        assert!(
            error.contains("Plan"),
            "the refusal quotes the operator's value: {error}"
        );
        assert!(
            error.contains("default") && error.contains("accept-edits"),
            "the refusal lists the accepted values: {error}"
        );

        let error = load_config_from(
            Some(&table("[policy]\nmode = \"plan\"\n")),
            env_of(&[("PRAX_MODE", "yolo")]),
            || PathBuf::from("/cwd"),
        )
        .expect_err("an unknown PRAX_MODE must refuse the load");
        assert!(
            error.contains("PRAX_MODE") && error.contains("yolo"),
            "the env refusal names its source and value: {error}"
        );

        // A non-string mode value is the same dangerous key.
        let error = load_config_from(Some(&table("[policy]\nmode = 5\n")), no_env, || {
            PathBuf::from("/cwd")
        })
        .expect_err("a non-string mode must refuse the load");
        assert!(
            error.contains("mode"),
            "the refusal names the mode key: {error}"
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
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                .expect("the test config loads");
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
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                .expect("the test config loads");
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

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"))
            .expect("the test config loads");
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
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                .expect("the test config loads");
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

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"))
            .expect("the test config loads");
        assert!(
            absent.hooks.is_empty(),
            "no [hooks] section is the normal hook-less boot"
        );
        assert!(
            warnings.is_empty(),
            "an absent [hooks] section warns nothing: {warnings:?}"
        );
    }

    /// RED (A-F1): `XDG_CONFIG_HOME` set and non-empty wins; else a
    /// non-empty `HOME` yields `$HOME/.config`; with NEITHER set there
    /// is NO configuration home — `None`, never the process cwd (the
    /// old `.` fallback read the operator store from
    /// `./.config/prax/trusted.toml`, inside the launch directory). An
    /// EMPTY variable counts as unset, exactly as before.
    #[test]
    fn config_home_resolves_from_the_handed_env_only() {
        let xdg = || Some(OsString::from("/xdg"));
        let home = || Some(OsString::from("/home"));
        assert_eq!(
            config_home(xdg(), home()),
            Some(PathBuf::from("/xdg")),
            "XDG_CONFIG_HOME wins over HOME"
        );
        assert_eq!(
            config_home(None, home()),
            Some(PathBuf::from("/home/.config")),
            "HOME yields $HOME/.config"
        );
        assert_eq!(
            config_home(Some(OsString::from("")), home()),
            Some(PathBuf::from("/home/.config")),
            "an empty XDG_CONFIG_HOME is unset"
        );
        assert_eq!(
            config_home(None, None),
            None,
            "no configuration home at all: None, never the cwd"
        );
        assert_eq!(
            config_home(None, Some(OsString::from(""))),
            None,
            "an empty HOME is unset too"
        );
        assert_eq!(
            config_home(xdg(), None),
            Some(PathBuf::from("/xdg")),
            "XDG_CONFIG_HOME alone is enough"
        );
    }

    /// The store path shape under an explicit config home; the
    /// explicit-home arm never reads the environment (the `None` arm's
    /// env read is pinned by the boot-level gate test).
    #[test]
    fn trust_store_path_sits_under_the_handed_home() {
        assert_eq!(
            trust_store_path(Some(Path::new("/xdg"))),
            Some(PathBuf::from("/xdg/prax/trusted.toml")),
            "the documented shape: <config home>/prax/trusted.toml"
        );
        assert_eq!(
            trust_store_path(Some(Path::new("/home/.config"))),
            Some(PathBuf::from("/home/.config/prax/trusted.toml")),
        );
    }

    /// RED (pd6-trust, rewritten by fx1-trust-store): the trust record
    /// moved OUT of the workspace into the operator-level store. The
    /// rule, pure and on the filesystem at an explicit store path: a
    /// recorded directory (its CANONICAL path — a symlinked alias
    /// resolves to the same key) is trusted; a corrupt store trusts
    /// nothing; `PRAX_TRUST=1` stays the exact CI escape hatch.
    #[test]
    fn the_trust_store_round_trips_and_the_env_stays_strict() {
        let root = std::env::temp_dir().join(format!("prax-trust-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("config").join("prax").join("trusted.toml");
        let trusted = root.join("project-a");
        let other = root.join("project-b");
        for dir in [trusted.clone(), other.clone()] {
            std::fs::create_dir_all(&dir).expect("workspace dirs");
        }

        // Nothing recorded: untrusted, and the CI env is exact.
        assert!(
            !is_trusted(&store, &trusted),
            "an absent store trusts nothing"
        );
        assert!(
            trusted_from(Some(store.as_path()), &trusted, Some("1")),
            "PRAX_TRUST=1 is the CI escape hatch"
        );
        assert!(
            !trusted_from(Some(store.as_path()), &trusted, Some("0"))
                && !trusted_from(Some(store.as_path()), &trusted, Some("yes"))
                && !trusted_from(Some(store.as_path()), &trusted, None),
            "any other env value is untrusted, not truthy-parsed"
        );
        // No configuration home, no store: nothing is trusted — and the
        // CI escape hatch still lifts (A-F1, fail closed).
        assert!(
            !trusted_from(None, &trusted, None),
            "a missing store trusts nothing"
        );
        assert!(
            trusted_from(None, &trusted, Some("1")),
            "the CI escape hatch survives a missing store"
        );

        // The record writes, reads back, and covers exactly its
        // directory — through a symlinked alias too.
        write_trust(&store, &trusted).expect("the trust record writes");
        assert!(is_trusted(&store, &trusted), "the recorded dir is trusted");
        assert!(!is_trusted(&store, &other), "another dir stays untrusted");
        let alias = root.join("alias-to-a");
        std::os::unix::fs::symlink(&trusted, &alias).expect("the alias link");
        assert!(
            is_trusted(&store, &alias),
            "a symlinked alias resolves to the same canonical key"
        );

        // The store file is sorted, deduplicated, human-editable TOML.
        write_trust(&store, &trusted).expect("a repeat write is idempotent");
        let text = std::fs::read_to_string(&store).expect("the store reads");
        assert!(text.contains("trusted = ["), "the documented shape: {text}");
        let recorded: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("project-a"))
            .map(str::trim)
            .collect();
        assert_eq!(recorded.len(), 1, "deduplicated: {text}");

        // A corrupt store trusts NOTHING (fail closed), and a write
        // over it starts the list honestly from the new record — the
        // unreadable entries are not silently resurrected.
        std::fs::write(&store, "this is [ not toml").expect("the corrupt store");
        assert!(
            !is_trusted(&store, &trusted),
            "a corrupt store trusts nothing"
        );
        write_trust(&store, &other).expect("the rewrite records the new dir");
        assert!(
            is_trusted(&store, &other),
            "the write over a corrupt store records its own directory"
        );
        assert!(
            !is_trusted(&store, &trusted),
            "an unreadable record is not silently resurrected: {}",
            std::fs::read_to_string(&store).unwrap_or_default()
        );

        // The trust key ignores anything the workspace carries: an
        // in-tree `.prax/trusted` file is no longer consulted (the
        // fx1 migration: existing markers are ignored, run /trust
        // once).
        std::fs::create_dir_all(trusted.join(".prax")).expect("the .prax dir");
        std::fs::write(trusted.join(".prax/trusted"), "").expect("the legacy marker");
        std::fs::write(&store, "trusted = []\n").expect("an empty store");
        assert!(
            !is_trusted(&store, &trusted),
            "the in-workspace marker is not trust"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The trust key is the directory the caller hands in — the launch
    /// directory — never a value read out of the gated `prax.toml`:
    /// trusting one directory says nothing about a sibling that merely
    /// POINTS at it via `[workspace] root`. (The boot-level pin lives
    /// in `tests/boot.rs`; this pins the seam's own contract.)
    #[test]
    fn the_trust_key_is_the_handed_launch_directory() {
        let root = std::env::temp_dir().join(format!("prax-trust-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("config").join("prax").join("trusted.toml");
        let launch = root.join("launch");
        let pointed = root.join("inner");
        std::fs::create_dir_all(&launch).expect("the launch dir");
        std::fs::create_dir_all(&pointed).expect("the pointed dir");
        std::fs::write(launch.join("prax.toml"), "[workspace]\nroot = \"inner\"\n")
            .expect("the hostile root pointer");
        write_trust(&store, &pointed).expect("the operator trusted the pointed dir");
        assert!(
            !trusted_from(Some(store.as_path()), &launch, None),
            "pointing the workspace root at a trusted dir does not trust the launch dir"
        );
        assert!(
            trusted_from(Some(store.as_path()), &pointed, None),
            "the trusted dir itself is trusted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The trust key matches the EXACT directory, never a prefix:
    /// trusting `<root>/proj` must not bless `<root>/project-evil` or
    /// `<root>/proje` (siblings that merely share the name's head), and
    /// a SUBDIRECTORY is not the trusted dir either — a regression to a
    /// raw string or path prefix match fails on the first two (and the
    /// last, for the path-prefix shape). The recorded directory's own
    /// other spellings (`/./`, a trailing slash) stay trusted:
    /// `is_trusted` canonicalizes the launch dir before comparing, so
    /// they resolve to the same key.
    #[test]
    fn the_trust_key_matches_the_exact_directory_never_a_prefix() {
        let root = std::env::temp_dir().join(format!("prax-trust-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("config").join("prax").join("trusted.toml");
        let proj = root.join("proj");
        let evil = root.join("project-evil");
        let near = root.join("proje");
        let inner = proj.join("inner");
        for dir in [&proj, &evil, &near, &inner] {
            std::fs::create_dir_all(dir).expect("workspace dirs");
        }
        write_trust(&store, &proj).expect("the trust record writes");
        assert!(is_trusted(&store, &proj), "the recorded dir is trusted");
        assert!(
            !is_trusted(&store, &evil),
            "a sibling sharing the name's head is NOT trusted"
        );
        assert!(
            !is_trusted(&store, &near),
            "a shorter-prefix sibling is NOT trusted"
        );
        assert!(
            !is_trusted(&store, &inner),
            "a subdirectory is not the trusted dir"
        );
        // The same directory's other spellings resolve to the same key.
        assert!(
            is_trusted(&store, &proj.join(".")),
            "`/./` is the same directory"
        );
        let trailing = PathBuf::from(format!("{}/", proj.display()));
        assert!(
            is_trusted(&store, &trailing),
            "a trailing slash is the same directory"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// RED (lost update): the read-modify-write had a FIXED sibling
    /// staging name and no lock, so two prax processes trusting two
    /// DIFFERENT directories at once could interleave so one directory
    /// was silently never persisted although its `/trust` returned Ok —
    /// the next boot there fails closed. Both must always end up in the
    /// store. The interleaving is raced from a start barrier over
    /// several rounds so the pre-fix window (both read before either
    /// renames) is hit.
    #[test]
    fn concurrent_trusts_of_different_dirs_both_persist() {
        const ROUNDS: usize = 200;
        let root = std::env::temp_dir().join(format!("prax-trust-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("config").join("prax").join("trusted.toml");
        let dirs: Vec<PathBuf> = (0..2)
            .map(|index| {
                let dir = root.join(format!("proj-{index}"));
                std::fs::create_dir_all(&dir).expect("workspace dirs");
                dir
            })
            .collect();
        for _ in 0..ROUNDS {
            let _ = std::fs::remove_file(&store);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(dirs.len()));
            let writers: Vec<_> = dirs
                .iter()
                .map(|dir| {
                    let store = store.clone();
                    let dir = dir.clone();
                    let barrier = std::sync::Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        write_trust(&store, &dir).expect("the trust write succeeds");
                    })
                })
                .collect();
            for writer in writers {
                writer.join().expect("the writer thread finishes");
            }
            let recorded = read_trust_store(&store).unwrap_or_default();
            assert_eq!(
                recorded.len(),
                2,
                "both concurrent trusts must persist: {recorded:?}"
            );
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
            load_config_from(Some(&config_table), no_env, || PathBuf::from("/cwd"))
                .expect("the test config loads");
        assert_eq!(file_only.sandbox_mode, "bwrap");
        assert!(file_only.sandbox_share_net, "share_net opt-in loads");
        assert!(
            warnings.is_empty(),
            "a known mode warns nothing: {warnings:?}"
        );

        let (unknown, warnings) =
            load_config_from(Some(&table("[sandbox]\nmode = \"jail\"\n")), no_env, || {
                PathBuf::from("/cwd")
            })
            .expect("the test config loads");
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
        )
        .expect("the test config loads");
        assert!(!bad_bool.sandbox_share_net, "the non-bool is skipped");
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        assert!(warnings[0].contains("share_net"), "{warnings:?}");

        let (absent, warnings) = load_config_from(None, no_env, || PathBuf::from("/cwd"))
            .expect("the test config loads");
        assert_eq!(absent.sandbox_mode, "unconfined", "the default mode");
        assert!(!absent.sandbox_share_net, "the default keeps the net in");
        assert!(
            warnings.is_empty(),
            "an absent [sandbox] warns nothing: {warnings:?}"
        );
    }

    /// RED (round 5, TUI config): the cwd reader cannot serve a boot
    /// over an arbitrary root — the TUI needed the loader to read the
    /// WORKSPACE root's `prax.toml`. `load_config_at` reads the handed
    /// root's file (and falls back to it for the workspace), leaving
    /// the process cwd untouched; an absent file is the normal default
    /// boot.
    #[test]
    fn load_config_at_reads_the_handed_root() {
        let root = std::env::temp_dir().join(format!("prax-config-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root dir");
        std::fs::write(
            root.join("prax.toml"),
            "[policy]\nrules = [{ namespace = \"builtin\", name = \"view\", \
             effect = \"deny\" }]\n",
        )
        .expect("the config file");
        let config = load_config_at(&root).expect("a valid security posture loads");
        assert_eq!(
            config.policy_rules.len(),
            1,
            "the handed root's file loads: {:?}",
            config.policy_rules
        );
        assert_eq!(config.policy_rules[0].target, "builtin/view");
        assert_eq!(
            config.workspace, root,
            "the workspace falls back to the handed root"
        );

        // No file at the root: the default boot, no rules.
        let bare = std::env::temp_dir().join(format!("prax-config-at-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bare);
        std::fs::create_dir_all(&bare).expect("bare dir");
        let config = load_config_at(&bare).expect("an absent file is the default boot");
        assert!(
            config.policy_rules.is_empty(),
            "an absent file is the default boot"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }
}
