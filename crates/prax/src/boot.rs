//! The boot assembly: one builder for the whole stack, shared by the
//! CLI binary, the TUI, and the scenario harness.
//!
//! [`boot_stack`] boots the defaults; [`BootStackBuilder`] is the same
//! assembly with the two override points rigs and embedders need — a
//! caller-supplied model seam and a single-plugin swap — without
//! forking the boot internals.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cordis_core::{Context, Plugin, Service};
use prax_agent_registry::AgentRegistryPlugin;
use prax_approval::ApprovalPlugin;
use prax_compaction::CompactionPlugin;
use prax_compaction::compact::CompactionPolicy;
use prax_contract::approval::{ApprovalDeciderService, ApprovalLedgerSlot};
use prax_contract::auth::{PrincipalId, WorkspaceId};
use prax_contract::ledger::EffectLedgerSlot;
use prax_contract::llm::{ModelClient, ModelClientService, ModelRoute};
use prax_contract::prompt::SystemPromptSlot;
use prax_contract::sandbox::SandboxPreflightSlot;
use prax_contract::service::{ServiceName, required_for_posture};
use prax_contract::session::{AgentRegistrySlot, SessionStoreSlot};
use prax_contract::terminal::{TerminalExecutor, TerminalExecutorService};
use prax_contract::tool::{
    ChildCeilingSlot, ToolExecutorSlot, ToolRegistrySlot, VerdictPolicySlot,
};
use prax_contract::turn::TurnDriverSlot;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;
use prax_durable_react_agent_loop::ReactLoopPlugin;
use prax_durable_react_agent_loop::driver::BackoffPolicy;
use prax_frontend_gateway::http::router;
use prax_frontend_gateway::state::{ModeStatus, ModeStatusRead, ModeSwitch};
use prax_frontend_gateway::{GatewayPlugin, GatewayService};
use prax_llm_openai_provider::routes::Routes;
use prax_llm_openai_provider::service::LlmService;
use prax_llm_openai_provider::{LlmPlugin, LlmPluginError};
use prax_mcp_manager::McpManagerPlugin;
use prax_mcp_manager::McpManagerService;
use prax_mcp_manager::ServerSpec;
use prax_permission_policy::LivePolicy;
use prax_permission_policy::PermissionPlugin;
use prax_permission_policy::policy::Rule;
use prax_sessions::core::SessionPersistenceService;
use prax_sessions::{CheckpointPolicyPlugin, PersistencePlugin, SessionPlugin};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::{TerminalPlugin, TerminalPluginError};
use prax_skill::SkillPlugin;
use prax_system_prompt::SystemPromptPlugin;
use prax_tools::Hooks;
use prax_tools::ToolExecutorPlugin;
use prax_tools::registry_plugin::ToolsPlugin;
use serde::de::DeserializeOwned;

use crate::config::{fallback_model, route_config};
use crate::policy::boot_policy;
use crate::summarizer::LlmSummarizer;

/// What to boot. The CLI serves the full stack; `--turn`, the TUI, and
/// the scenario harness boot headless variants through the same call.
#[derive(Clone)]
pub struct StackConfig {
    /// Boot the frontend gateway (HTTP + SSE on `port`) — the serve
    /// posture. When off, nothing listens and `ask` verdicts have no
    /// decider, so pair it with the permissive policy.
    pub gateway: bool,
    /// `builtin/run` asks a human (serve posture, decider = gateway);
    /// permissive allows it (headless turns, tests). Pairing this with
    /// `gateway: true` is refused at boot — a reachable listener that
    /// auto-approves `builtin/run` is the posture the gateway exists
    /// to gate.
    pub permissive: bool,
    /// The agent's workspace: shell cwd baseline, skill tree, file
    /// tools, searches — everything confines to this root.
    pub workspace: PathBuf,
    /// Durable session logs live under `<data_dir>/sessions`.
    pub data_dir: PathBuf,
    /// The gateway port (serve mode only).
    pub port: u16,
    /// The gateway's static bearer token (serve mode only); `None`
    /// leaves the listener open. Handed to the gateway as data —
    /// nothing is written back into the process environment.
    pub token: Option<String>,
}

impl std::fmt::Debug for StackConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a secret: its presence is diagnosable, its
        // value never printed.
        f.debug_struct("StackConfig")
            .field("gateway", &self.gateway)
            .field("permissive", &self.permissive)
            .field("workspace", &self.workspace)
            .field("data_dir", &self.data_dir)
            .field("port", &self.port)
            .field("token", &self.token.is_some())
            .finish()
    }
}

/// A fully booted stack. `shutdown()` the host when done; when
/// [`StackConfig::gateway`] was set, serve `app` on `listener`.
#[expect(
    missing_debug_implementations,
    reason = "Host/Router are finish_non_exhaustive by design; this is an assembly handle"
)]
pub struct BootedStack {
    /// The live boot context — resolve services from it.
    pub ctx: Context,
    /// The booted host; `shutdown()` disposes everything in reverse.
    pub host: Host,
    /// Where the gateway answers (serve mode only).
    pub addr: Option<std::net::SocketAddr>,
    /// The assembled gateway router (serve mode only).
    pub app: Option<axum::Router>,
    /// The bound listener to hand to `axum::serve` (serve mode only).
    pub listener: Option<tokio::net::TcpListener>,
}

/// One pending single-plugin swap: the registration closure that
/// installs the replacement under the (already validated) registry key.
struct PluginOverride {
    register: Box<dyn Fn(&mut PluginRegistry) + Send + Sync>,
}

/// Operator-configured policy knobs, handed in through
/// [`BootStackBuilder::with_policy_config`]: the initial permission
/// mode, the `prax.toml` rule rows, and the command-prefix allowlist.
/// The config load (`load_config`) has already warned about and
/// skipped every invalid entry, and validated the mode against the
/// known vocabulary. `Default` reproduces today's boot exactly: the
/// posture default policy, no file rules, no allowlist, trusted.
#[derive(Clone, Debug)]
pub struct PolicyConfig {
    /// The initial mode (one of [`KNOWN_MODES`]); `None` = the posture
    /// default — `permissive` for headless boots, `default` (serve)
    /// otherwise. A serve boot whose initial mode is `permissive` is
    /// the refused gateway+permissive pairing, now via the mode knob.
    pub initial_mode: Option<String>,
    /// The operator's rule rows, layered BEFORE the mode's own rules
    /// (first match wins: a file row refines the mode's blanket
    /// grants; an empty list is the pure mode default).
    pub file_rules: Vec<Rule>,
    /// Commands starting with one of these prefixes run ask-free where
    /// the mode would ask (`prax.toml [policy.allow]
    /// command_prefixes`). A deny is never widened.
    pub command_prefixes: Vec<String>,
    /// Whether the workspace is trusted for full-posture effects
    /// (the launch directory is recorded in the operator-level trust
    /// store — `${XDG_CONFIG_HOME:-$HOME/.config}/prax/trusted.toml` —
    /// or `PRAX_TRUST=1` for CI; the caller computes it with
    /// [`crate::config::workspace_trusted`], keyed on the LAUNCH
    /// directory, never a root read from the gated file).
    /// `false` boots the RESTRICTED posture (the plan shape with the
    /// trust's own refusal reason) regardless of the initial mode AND
    /// withholds everything else file-derived: no file rules compose,
    /// no `[mcp.servers]` spawn, no `[hooks]` attach, no
    /// workspace-controlled prompt content — loudly, with a boot
    /// note — until the operator trusts. The raw file rules still
    /// reach the mode composition, so a post-trust switch reloads
    /// them. `Default` is `true`: every boot that does not opt into
    /// the trust check behaves exactly as before.
    pub trusted: bool,
}

/// The trust-write seam the gateway's `POST /v1/trust` lifts through:
/// where the operator-level trust store lives and which directory is
/// this boot's LAUNCH directory — the same directory
/// [`PolicyConfig::trusted`] was computed from (the trust key is never
/// a root read out of the gated file). The route hands both to
/// [`trust_session`](crate::policy::trust_session), the same
/// persist-then-lift flow the TUI's `/trust` runs. Handed in through
/// [`BootStackBuilder::with_trust_seam`]; absent, the route honestly
/// refuses — the pre-seam behavior every boot without one keeps.
#[derive(Clone, Debug)]
pub struct TrustSeam {
    /// The operator-level trust store ([`crate::config::
    /// trust_store_path`]'s shape: `<config home>/prax/trusted.toml`;
    /// tests hand an isolated path).
    pub store: PathBuf,
    /// The launch directory — the trust key the record stores.
    pub launch_dir: PathBuf,
}

impl Default for PolicyConfig {
    /// The trusted default: boots that never heard of the trust gate
    /// keep today's behavior bit for bit.
    fn default() -> Self {
        Self {
            initial_mode: None,
            file_rules: Vec::new(),
            command_prefixes: Vec::new(),
            trusted: true,
        }
    }
}

impl PolicyConfig {
    /// The boot's [`WorkspaceTrust`] from the operator's flag: the
    /// named posture the boot call site hands to [`boot_policy`].
    fn trust(&self) -> crate::policy::WorkspaceTrust {
        if self.trusted {
            crate::policy::WorkspaceTrust::Trusted
        } else {
            crate::policy::WorkspaceTrust::Untrusted
        }
    }
}

/// Operator-configured sandbox knobs, handed in through
/// [`BootStackBuilder::with_sandbox_config`]: the `prax.toml
/// [sandbox]` confinement mode, the network opt-in under `bwrap`, and
/// the bubblewrap binary the boot probes. `Default` reproduces today's
/// boot exactly: the honest-unconfined engine.
#[derive(Clone, Debug)]
pub struct SandboxConfig {
    /// `"unconfined"` (the honest report — the default) or `"bwrap"`
    /// (the bubblewrap engine, refused at boot when the binary is
    /// absent). Any other name refuses the boot.
    pub mode: String,
    /// Keep the network namespace shared under `bwrap` (`[sandbox]
    /// share_net`); the default confines commands off the network.
    pub share_net: bool,
    /// The bubblewrap binary the boot probes. The canonical default is
    /// [`BWRAP_BIN`]; tests point this at an absent path to prove the
    /// refusal loudly.
    pub bwrap_path: PathBuf,
}

impl Default for SandboxConfig {
    /// The honest-unconfined boot: `mode = "unconfined"` (where
    /// `share_net` is moot) over the canonical bubblewrap path.
    fn default() -> Self {
        Self {
            mode: "unconfined".to_owned(),
            share_net: false,
            bwrap_path: PathBuf::from(prax_sandbox_linux::BWRAP_BIN),
        }
    }
}

impl std::fmt::Debug for PluginOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginOverride").finish_non_exhaustive()
    }
}

/// The boot assembly with its override points. The defaults reproduce
/// [`boot_stack`] exactly (the function is a thin wrapper over
/// `BootStackBuilder::new(config).build()`); the overrides are
/// additive, each documented for what it is for, and each exists for a
/// proven consumer:
///
/// - [`model_client`](BootStackBuilder::model_client): supply the
///   model seam (`prax/model-client`) yourself — a scripted client for
///   tests, a different provider for an embedded build — without
///   forking the boot. The provider wiring for `prax/llm` stays on the
///   same routes; only the seam the agent loop (and the compaction
///   summarizer) resolve is replaced.
/// - [`policy_config`](BootStackBuilder::with_policy_config): carry
///   the operator's policy knobs into the boot (initial permission
///   mode, `prax.toml` rule rows, command-prefix allowlist). Absent,
///   the boot is the posture-default boot it always was.
/// - [`mcp_servers`](BootStackBuilder::with_mcp_servers): carry the
///   trusted profile's MCP stdio servers into the boot. Absent or
///   empty, the boot is the zero-server boot it always was.
/// - [`sandbox`](BootStackBuilder::with_sandbox_config): carry the
///   operator's sandbox knobs (the `[sandbox]` confinement mode) into
///   the boot. Absent, the boot is the honest-unconfined boot it
///   always was; `mode = "bwrap"` swaps BOTH the sandbox engine and
///   the terminal composition, and is refused when the binary is
///   absent.
/// - [`plugin_override`](BootStackBuilder::plugin_override): swap ONE
///   registered plugin by its registry key before boot (a fake gateway
///   in tests, a variant plugin for a scenario). The key must be one
///   the defaults register — overrides never add plugins.
///
/// `build` validates the SAME invariants as [`boot_stack`] (the
/// refused gateway+permissive pairing, the readiness probes, and now
/// also the override keys — fail-closed, before anything spawns) and
/// lands in the SAME fail-closed boot transaction.
pub struct BootStackBuilder {
    /// What to boot.
    config: StackConfig,
    /// The operator's policy knobs (initial mode, file rules,
    /// command allowlist); `Default` = today's posture defaults.
    policy: PolicyConfig,
    /// The trusted profile's MCP stdio servers; empty = the
    /// zero-server boot.
    mcp_servers: Vec<ServerSpec>,
    /// The operator's pre/post dispatch hooks; empty = the hook-less
    /// boot (the executor dispatches exactly as it always did).
    hooks: Hooks,
    /// The operator's sandbox knobs; `Default` = the unconfined boot.
    sandbox: SandboxConfig,
    /// The caller-supplied model seam, if any.
    model: Option<Arc<dyn ModelClient>>,
    /// The gateway's trust-write seam (see [`TrustSeam`]); `None` — the
    /// default — leaves `POST /v1/trust` honestly refusing.
    trust_seam: Option<TrustSeam>,
    /// Pending single-plugin swaps, keyed by registry key (a repeated
    /// key keeps the last one).
    overrides: BTreeMap<String, PluginOverride>,
}

impl std::fmt::Debug for BootStackBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootStackBuilder")
            .field("config", &self.config)
            .field("policy", &self.policy)
            .field("mcp_servers", &self.mcp_servers.len())
            .field(
                "hooks",
                &(self.hooks.pre_tool.len(), self.hooks.post_tool.len()),
            )
            .field("sandbox", &self.sandbox)
            .field("model_client", &self.model.is_some())
            .field("trust_seam", &self.trust_seam.is_some())
            .field(
                "plugin_overrides",
                &self.overrides.keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl BootStackBuilder {
    /// The default assembly for `config` — exactly what [`boot_stack`]
    /// does, no overrides applied.
    #[must_use]
    pub fn new(config: StackConfig) -> Self {
        Self {
            config,
            policy: PolicyConfig::default(),
            mcp_servers: Vec::new(),
            hooks: Hooks::default(),
            sandbox: SandboxConfig::default(),
            model: None,
            trust_seam: None,
            overrides: BTreeMap::new(),
        }
    }

    /// Carry the operator's hooks into the boot: `pre_tool` vetoes
    /// before every dispatch, `post_tool` observes after every
    /// settlement (see `prax_tools::Hooks`). An empty [`Hooks`] is
    /// exactly the hook-less boot.
    ///
    /// [`Hooks`]: prax_tools::Hooks
    #[must_use]
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Carry the operator's sandbox knobs into the boot: the
    /// `[sandbox]` confinement mode, the network opt-in under `bwrap`,
    /// and the bubblewrap binary to probe (see [`SandboxConfig`]).
    /// Without this call the boot is exactly the unconfined boot it
    /// always was; `mode = "bwrap"` is REFUSED here when the binary is
    /// absent — loudly, before anything spawns.
    #[must_use]
    pub fn with_sandbox_config(mut self, sandbox: SandboxConfig) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Carry the trusted profile's MCP stdio servers into the boot:
    /// each one spawns and handshakes during the boot's plugin phase,
    /// its tools register through the registry slot, and one that
    /// fails to start is dropped with a printed warning. An empty (or
    /// absent) list is exactly the zero-server boot.
    #[must_use]
    pub fn with_mcp_servers(mut self, servers: Vec<ServerSpec>) -> Self {
        self.mcp_servers = servers;
        self
    }

    /// Carry the operator's policy knobs into the boot: the initial
    /// permission mode, the `prax.toml` rule rows, and the
    /// command-prefix allowlist (see [`PolicyConfig`]). Without this
    /// call the boot is exactly the pre-policy-config boot.
    #[must_use]
    pub fn with_policy_config(mut self, policy: PolicyConfig) -> Self {
        self.policy = policy;
        self
    }

    /// Carry the gateway's trust-write seam into the boot (see
    /// [`TrustSeam`]): `POST /v1/trust` persists the operator-level
    /// record for this launch directory into this store, through the
    /// same flow the TUI's `/trust` runs. Without it the route honestly
    /// refuses — the pre-seam behavior every boot without one keeps.
    #[must_use]
    pub fn with_trust_seam(mut self, seam: TrustSeam) -> Self {
        self.trust_seam = Some(seam);
        self
    }

    /// Replace the model seam the agent loop resolves — the red-team
    /// rig's need: script the model through the REAL boot (full plugin
    /// set, readiness probes, fail-closed transaction) and serve turns
    /// off the script, or bind a different provider for an embedded
    /// build. `prax/llm` still publishes the provider service over the
    /// same routes (informational — no core consumer resolves it); only
    /// the `prax/model-client` slot — the loop's ONLY view of a model —
    /// carries `model`, together with the same default route the
    /// default wiring would publish (the provider resolves routes by
    /// name inside each request; the caller cannot invent one).
    #[must_use]
    pub fn model_client(mut self, model: Arc<dyn ModelClient>) -> Self {
        self.model = Some(model);
        self
    }

    /// Swap ONE registered plugin before boot. Test-facing: this hook
    /// exists for test rigs and embedded builds — a fake gateway in a
    /// test, a variant plugin in a scenario harness — and no shipped
    /// boot path calls it (the shipped `boot_stack` boots the defaults
    /// unchanged). `name` is the plugin's
    /// registry key (as used by the profile selections — `"llm"`,
    /// `"system-prompt"`, `"gateway"`, …); `plugin` is the replacement,
    /// which must publish the same services the default published (the
    /// profile selections and readiness probes are unchanged and still
    /// enforced).
    ///
    /// The boot is REFUSED (before anything spawns) when `name` is not
    /// a registered key — overrides replace one default plugin, they
    /// never add one. Overrides apply after the defaults, so a plugin
    /// override of `"llm"` also wins over
    /// [`model_client`](BootStackBuilder::model_client); overriding the
    /// same key twice keeps the last one.
    #[must_use]
    pub fn plugin_override<P>(mut self, name: &str, plugin: P) -> Self
    where
        P: Plugin + Clone + Send + Sync + 'static,
        P::Config: DeserializeOwned,
        P::PrepareError: std::error::Error,
    {
        let key = name.to_owned();
        self.overrides.insert(
            key.clone(),
            PluginOverride {
                register: Box::new(move |registry: &mut PluginRegistry| {
                    registry.register_plugin(&key, plugin.clone());
                }),
            },
        );
        self
    }

    /// Boot with the configured overrides.
    ///
    /// # Errors
    ///
    /// Any refused boot or wiring step, exactly as [`boot_stack`]: the
    /// gateway+permissive posture (via the flag or the initial mode),
    /// an override naming a plugin the defaults do not register,
    /// boot/readiness failures, and (serve mode) bind failures —
    /// startup problems are operator-facing.
    ///
    /// # Panics
    ///
    /// Panics if the builtin or skill plugin's prepare step fails — both
    /// are infallible by construction (unit-config prepare).
    pub async fn build(self) -> Result<BootedStack, String> {
        let skill_catalog = Arc::new(prax_skill::SkillCatalog::new(self.config.workspace.clone()));
        let policy = self.policy;
        // The trust gate gates EVERYTHING file-derived: an untrusted
        // workspace's boot withholds the file's MCP servers and hooks
        // wholesale (the policy rules are withheld inside
        // `boot_policy`; the mode composition below keeps the raw rows
        // so a post-trust switch reloads them). The withholding is
        // loud, and the zero-server boot is byte-identical to the
        // pre-feature boot.
        let (mcp_servers, hooks) = if policy.trusted {
            (self.mcp_servers, self.hooks)
        } else {
            emit_boot_warnings(&[UNTRUSTED_WITHHOLDING_NOTE.to_owned()]);
            (Vec::new(), Hooks::default())
        };
        assemble(
            &self.config,
            &policy,
            &mcp_servers,
            &hooks,
            &self.sandbox,
            self.model.as_ref(),
            self.trust_seam.as_ref(),
            &self.overrides,
            &skill_catalog,
        )
        .await
    }
}

/// Boot the whole stack per `config` — the posture defaults, no policy
/// config, no overrides. See [`StackConfig`] and
/// [`BootStackBuilder::with_policy_config`].
///
/// # Errors
///
/// Any refused boot or wiring step, as a human-readable string
/// (startup problems are operator-facing).
///
/// # Panics
///
/// Panics if the builtin or skill plugin's prepare step fails — both
/// are infallible by construction (unit-config prepare).
pub async fn boot_stack(config: &StackConfig) -> Result<BootedStack, String> {
    BootStackBuilder::new(config.clone()).build().await
}

/// The operator-facing note an untrusted boot prints once, naming what
/// was withheld and the way out (the config load's warning pattern).
const UNTRUSTED_WITHHOLDING_NOTE: &str = "workspace is not trusted: the prax.toml policy \
     rules, MCP servers and hooks are withheld and the session boots read-only \
     restricted — /trust lifts the policy rules into this session (MCP servers \
     and hooks arrive with the next boot); PRAX_TRUST=1 where no dialog is \
     possible";

/// The initial permission mode for a boot: the operator's configured
/// mode, else the posture default — `permissive` headless, `default`
/// (serve) behind the gateway. The config load has already validated
/// any configured name.
fn resolved_initial_mode<'a>(config: &StackConfig, policy: &'a PolicyConfig) -> &'a str {
    policy
        .initial_mode
        .as_deref()
        .unwrap_or(if config.permissive {
            "permissive"
        } else {
            "default"
        })
}

/// The refused postures, fail-closed before anything spawns: a
/// reachable listener paired with a policy that auto-approves
/// `builtin/run` is exactly what the gateway's ask-decider exists to
/// prevent — via the `permissive` flag or via the initial mode.
fn refused_posture(config: &StackConfig, policy: &PolicyConfig) -> Result<(), String> {
    // Refused posture: a reachable listener that auto-approves
    // `builtin/run` is exactly what the gateway's ask-decider exists to
    // prevent. Serve mode pairs the gateway with the ask policy;
    // headless boots pair permissive with no listener at all.
    if config.gateway && config.permissive {
        return Err(
            "refused boot: gateway + permissive would listen on the network \
             while auto-approving every `builtin/run` — serve mode must pair \
             the gateway with `permissive: false` (the human decides); \
             headless boots must pair `permissive: true` with `gateway: false`"
                .to_owned(),
        );
    }
    // The same invariant through the mode knob: a serve boot whose
    // INITIAL mode is permissive is the same listener + auto-approve
    // pairing, reached via `prax.toml [policy] mode` or `PRAX_MODE`.
    if config.gateway && resolved_initial_mode(config, policy) == "permissive" {
        return Err(
            "refused boot: gateway + initial mode \"permissive\" would listen \
             on the network while auto-approving every `builtin/run` — serve \
             mode must pair the gateway with a mode that asks (the human \
             decides); headless boots may start `permissive` with no gateway"
                .to_owned(),
        );
    }
    Ok(())
}

/// The boot transaction, parameterized by the builder's policy config,
/// MCP servers, hooks, model override, and plugin overrides.
/// `boot_stack` runs it with all defaults.
#[expect(
    clippy::too_many_arguments,
    reason = "each parameter is one resolved builder knob passed through \
              to `build_registry`; grouping them would trade a flat, \
              documented list for a wrapper type with one construction site"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the fail-closed boot transaction must read as one ordered \
              sequence — split it and the reverse-order teardown story \
              loses its single home"
)]
async fn assemble(
    config: &StackConfig,
    policy: &PolicyConfig,
    mcp_servers: &[ServerSpec],
    hooks: &Hooks,
    sandbox: &SandboxConfig,
    model: Option<&Arc<dyn ModelClient>>,
    trust_seam: Option<&TrustSeam>,
    overrides: &BTreeMap<String, PluginOverride>,
    skill_catalog: &Arc<prax_skill::SkillCatalog>,
) -> Result<BootedStack, String> {
    refused_posture(config, policy)?;
    let ctx = Context::new();
    let registry = build_registry(
        config,
        policy,
        mcp_servers,
        hooks,
        sandbox,
        &ctx,
        model,
        trust_seam,
        overrides,
        skill_catalog,
    )?;
    let profile = profile(config.gateway);
    let host = Host::boot(
        &ctx,
        &profile,
        &registry,
        prax_contract::service::KNOWN_SERVICES,
        readiness(config.gateway),
    )
    .await
    .map_err(|error| format!("boot failed: {error:?}"))?;

    // Composition-root teardown: the session sink's cross-process write
    // leases. The sink outlives `shutdown()`'s fiber disposal — the
    // post-boot mounting publishes through the ROOT context, and cordis
    // keeps root-context registrations for the runtime's lifetime, so
    // the session store (and the sink behind it) is pinned past every
    // drop — and with it every flock it holds. Release the leases at
    // the one point every stack teardown passes through, so a second
    // boot over the same data dir in the same process can take them.
    let persistence = ctx
        .try_service::<SessionPersistenceService>()
        .map_err(|error| format!("session persistence unavailable: {error}"))?;
    let host = host.with_teardown({
        let sink = Arc::clone(&persistence.sink);
        Arc::new(move || sink.release())
    });

    // Everything past `Host::boot` stays inside the fail-closed boot
    // transaction: any failure here tears the host down in reverse
    // spawn order before the error escapes — a half-booted stack never
    // leaks live fibers (dropping a `Host` does not tear it down).
    let wired = async {
        // Post-boot mounting, in order: the builtin tools (after the
        // gateway, when present, so the decider bridge resolves), then
        // skill, then the MCP tools, then the orchestration plugin
        // built over the live driver.
        let driver = ctx
            .try_service::<TurnDriverSlot>()
            .map_err(|error| format!("driver unavailable: {error}"))?;

        let builtin = prax_builtin_tools::BuiltinToolsPlugin::new(config.workspace.clone());
        let builtin_input = builtin
            .prepare(())
            .expect("builtin tools prepare is infallible");
        builtin
            .apply(ctx.clone(), &builtin_input)
            .await
            .map_err(|error| format!("builtin tools failed: {error:?}"))?;

        let skill = SkillPlugin::with_catalog(config.workspace.clone(), Arc::clone(skill_catalog));
        let skill_input = skill.prepare(()).expect("skill prepare is infallible");
        skill
            .apply(ctx.clone(), &skill_input)
            .await
            .map_err(|error| format!("skill failed: {error:?}"))?;

        mount_mcp(&ctx)?;

        // The child ceiling: the SEAM, never the policy engine's
        // concrete type — whatever published `prax/child-ceiling` bounds
        // delegation, so a replacement policy engine implementing the
        // contract traits boots through `plugin_override` (the terminal
        // standard, below).
        let ceiling = ctx
            .try_service::<ChildCeilingSlot>()
            .map_err(|error| format!("child ceiling unavailable: {error}"))?;
        let orchestration =
            prax_orchestration::OrchestrationPlugin::new(Arc::clone(&driver.runner))
                .with_ceiling(Arc::clone(&ceiling.ceiling));
        let orchestration_input = orchestration
            .prepare(())
            .expect("orchestration prepare is infallible");
        orchestration
            .apply(ctx.clone(), &orchestration_input)
            .await
            .map_err(|error| format!("orchestration failed: {error:?}"))?;

        // The control tools resolve the manager's interrupt seam from
        // the slot the orchestration plugin publishes — apply AFTER it.
        let control = prax_tool_subagent_control::ControlToolsPlugin;
        let control_input = control
            .prepare(())
            .expect("control tools prepare is infallible");
        control
            .apply(ctx.clone(), &control_input)
            .await
            .map_err(|error| format!("subagent control tools failed: {error:?}"))?;

        let mut bound: (
            Option<std::net::SocketAddr>,
            Option<axum::Router>,
            Option<tokio::net::TcpListener>,
        ) = (None, None, None);
        if config.gateway {
            let gateway = ctx
                .try_service::<GatewayService>()
                .map_err(|error| format!("gateway unavailable: {error}"))?;
            let app = router(Arc::clone(&gateway.state)).inner;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", config.port))
                .await
                .map_err(|error| format!("cannot bind 127.0.0.1:{}: {error}", config.port))?;
            let addr = listener
                .local_addr()
                .map_err(|error| format!("bound address unreadable: {error}"))?;
            bound = (Some(addr), Some(app), Some(listener));
        }
        Ok::<_, String>(bound)
    }
    .await;
    let (addr, app, listener) = match wired {
        Ok(bound) => bound,
        Err(error) => {
            if let Err(teardown) = host.shutdown().await {
                return Err(format!("{error}; boot rollback also failed: {teardown:?}"));
            }
            return Err(error);
        }
    };
    Ok(BootedStack {
        ctx,
        host,
        addr,
        app,
        listener,
    })
}

/// The MCP mount: the manager's boot warnings reach the operator (a
/// configured server that failed to start is dropped — visibly, never
/// silently; an empty server list warns nothing), then its tools
/// register through the SAME registry slot as every other provider.
/// The manager's connections opened during the plugin phase, so the
/// registration is a pure snapshot push — and a refusal fails the
/// boot (fail-closed), never a silently missing tool.
fn mount_mcp(ctx: &Context) -> Result<(), String> {
    let manager = ctx
        .try_service::<McpManagerService>()
        .map_err(|error| format!("mcp manager unavailable: {error}"))?;
    emit_boot_warnings(&manager.warnings());
    let registry = ctx
        .try_service::<ToolRegistrySlot>()
        .map_err(|error| format!("tool registry unavailable: {error}"))?;
    manager
        .register_tools(registry.registry.as_ref())
        .map_err(|error| format!("mcp tools failed: {error}"))?;
    Ok(())
}

/// Boot warnings reach the operator on stderr (the config load's own
/// pattern: warnings as data, the caller owns the output).
#[expect(
    clippy::print_stderr,
    reason = "boot warnings are operator-facing and belong on stderr"
)]
fn emit_boot_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("prax: warning: {warning}");
    }
}

/// One readiness probe: the catalogue row names it, the published type
/// proves the selected provider delivered what its consumers resolve —
/// the contract SEAM where one exists, the concrete service only where
/// the thing probed is the deliverable itself (the per-probe comments
/// in [`readiness`] state which and why).
fn probe<S: Service>(kind: ServiceName) -> ReadinessProbe {
    ReadinessProbe::published::<S>(kind.name())
}

/// One provider selection: the catalogue kind names the service, the
/// registry key names the plugin that publishes it.
fn selection(kind: ServiceName, plugin: &'static str) -> ProviderSelection {
    ProviderSelection::new(kind.name(), plugin)
}

/// Readiness probes covering every service the profile selects: a
/// missing or misnamed selection fails the boot here — loudly, at
/// startup — instead of surfacing later as a tool-mount failure. The
/// probe names come from the contract catalogue (kind → name); the
/// drift test pins the probed set to the catalogue's boot requirement.
/// Each probe demands the CONSUMED SEAM — the contract type the
/// consumer resolves — never the publishing plugin's concrete engine
/// type, so an alternative engine publishing only the seam boots
/// through `plugin_override` (the terminal standard below, carried to
/// every row with a seam).
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "one private flag selecting the gateway probes"
)]
fn readiness(gateway: bool) -> Vec<ReadinessProbe> {
    let mut probes = vec![
        // prax/session-persistence keeps the concrete probe: its only
        // consumer is the sibling `session` plugin of the same crate
        // (durable mode resolves exactly this type) and no contract seam
        // exists yet — a probe of anything else would demand evidence of
        // a publication no consumer needs.
        probe::<SessionPersistenceService>(ServiceName::SessionPersistence),
        probe::<SessionStoreSlot>(ServiceName::SessionStore),
        probe::<SystemPromptSlot>(ServiceName::SystemPrompt),
        probe::<ToolRegistrySlot>(ServiceName::ToolRegistry),
        probe::<ToolExecutorSlot>(ServiceName::ToolExecutor),
        // The approval SEAM, never the approval engine's concrete type:
        // the asking tool resolves the slot under the legacy rendezvous
        // `prax/approval`; any approval engine that publishes it is a
        // valid provider.
        probe::<ApprovalLedgerSlot>(ServiceName::Approval),
        // The effect-ledger SEAM, never the checkpoint engine's concrete
        // type: the effectful tools resolve the slot under the legacy
        // rendezvous `prax/checkpoint-policy`.
        probe::<EffectLedgerSlot>(ServiceName::CheckpointPolicy),
        // The verdict-policy SEAM, never the policy engine's concrete
        // type: self-gated tools resolve `prax/verdict-policy`.
        probe::<VerdictPolicySlot>(ServiceName::PermissionPolicy),
        // The child-ceiling SEAM the wiring below resolves to bound
        // delegation: any engine implementing the contract traits is a
        // valid ceiling, not just the shipped policy.
        probe::<ChildCeilingSlot>(ServiceName::ChildCeiling),
        probe::<AgentRegistrySlot>(ServiceName::AgentRegistry),
        // The terminal SEAM, never the shell engine's private type: any
        // engine that publishes `prax/terminal-executor` is a valid
        // provider, so an alternative boots through `plugin_override`.
        probe::<TerminalExecutorService>(ServiceName::TerminalExecutorBridge),
        // `prax/llm` rides beside the model seam but nothing resolves
        // it yet — informational, so the catalogue does not require it
        // and no probe watches it. A probe here would demand evidence
        // of a publication no consumer needs.
        probe::<ModelClientService>(ServiceName::ModelClient),
        probe::<TurnDriverSlot>(ServiceName::AgentDriverFactory),
        // The sandbox-preflight SEAM, never the sandbox engine's
        // concrete type: the command tool preflights through the slot
        // under the legacy rendezvous `prax/sandbox`, so an alternative
        // confinement engine publishing only it boots through
        // `plugin_override`.
        probe::<SandboxPreflightSlot>(ServiceName::Sandbox),
        // prax/mcp-manager keeps the concrete probe: the boot itself
        // resolves this exact type to emit its warnings and mount its
        // tools (like the gateway below, it is a deliverable the
        // wiring consumes, not a seam behind a consumer).
        probe::<McpManagerService>(ServiceName::McpManager),
    ];
    if gateway {
        // prax/frontend-gateway keeps the concrete probe: the gateway IS
        // the shipped frontend, not a seam behind a consumer — the
        // wiring below resolves this exact type to assemble the router.
        probes.push(probe::<GatewayService>(ServiceName::FrontendGateway));
        probes.push(probe::<ApprovalDeciderService>(
            ServiceName::ApprovalDeciderBridge,
        ));
    }
    probes
}

/// The `llm` plugin over the resolved route table, with the operator's
/// configured `[llm] fallback_model` behind the model seam when one is
/// set: the published `prax/model-client` becomes the retrying
/// `FallbackModelClient` (same endpoint, the fallback model id — see
/// the provider crate). `None` is the normal single-route boot. The
/// caller-supplied model override (`ModelOverrideLlmPlugin`) keeps its
/// own seam untouched — a caller-supplied model owns its fallback.
fn llm_plugin(routes: Routes, fallback: Option<String>) -> LlmPlugin {
    match fallback {
        Some(model) => LlmPlugin::new(routes).with_fallback_model(model),
        None => LlmPlugin::new(routes),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per resolved builder knob; the registry \
              registers them in the order they arrive, and a wrapper \
              type would obscure that mapping"
)]
fn build_registry(
    config: &StackConfig,
    policy: &PolicyConfig,
    mcp_servers: &[ServerSpec],
    hooks: &Hooks,
    sandbox: &SandboxConfig,
    ctx: &Context,
    model: Option<&Arc<dyn ModelClient>>,
    trust_seam: Option<&TrustSeam>,
    overrides: &BTreeMap<String, PluginOverride>,
    skill_catalog: &Arc<prax_skill::SkillCatalog>,
) -> Result<PluginRegistry, String> {
    let route_config = route_config();
    let route = Routes::new(vec![route_config.clone()]);
    let mut registry = PluginRegistry::new();
    registry.register_plugin(
        "persistence",
        PersistencePlugin::new(config.data_dir.join("sessions")),
    );
    registry.register_plugin("session", SessionPlugin::new());
    registry.register_plugin("system-prompt", SystemPromptPlugin::default());
    registry.register_plugin("tools", ToolsPlugin);
    registry.register_plugin("approval", ApprovalPlugin);
    registry.register_plugin("checkpoint-policy", CheckpointPolicyPlugin);
    registry.register_plugin("agent-registry", AgentRegistryPlugin);
    registry.register_plugin(
        "terminal",
        TerminalPlugin::with_default_cwd(&config.workspace),
    );
    // The permission engine boots from the resolved initial mode with
    // the operator's file rules layered first, and carries the
    // command-prefix allowlist. An UNTRUSTED launch directory (absent
    // from the operator-level trust store, `PRAX_TRUST` not `1`) boots
    // the restricted posture instead — `boot_policy` handles both. The
    // plugin keeps the live handle: the gateway's mode switch below
    // swaps THIS policy at runtime.
    let initial = boot_policy(
        policy.trust(),
        resolved_initial_mode(config, policy),
        &policy.file_rules,
    );
    let permission =
        PermissionPlugin::new_with_command_prefixes(initial, policy.command_prefixes.clone());
    let live_policy: Arc<LivePolicy> = permission.live_policy();
    registry.register_plugin("permission-policy", permission);
    // The composition every mode/trust seam shares: the operator's RAW
    // file rules (kept even when an untrusted boot withheld them — the
    // post-trust switches reload them), the boot's gateway posture
    // (which /trust posture a gateway-less boot lifts to), and the
    // trust read. Published in the context so the gateway closure and
    // `switch_mode`/`trust_session` resolve the SAME instance — a
    // switch can never land on a bare mode posture nor lift the gate.
    let composition = Arc::new(crate::policy::ModeComposition::new(
        policy.file_rules.clone(),
        config.gateway,
        policy.trusted,
    ));
    let _composition_publication = ctx
        .provide(Arc::clone(&composition))
        .map_err(|error| format!("mode composition unavailable: {error}"))?;
    registry.register_plugin(
        "tool-executor",
        // The operator's hooks ride the executor publication (empty =
        // the hook-less executor the boot always shipped).
        ToolExecutorPlugin::new(4).with_hooks(hooks.clone()),
    );
    wire_sandbox(&mut registry, config, sandbox)?;
    // The `llm` key publishes `prax/llm` AND `prax/model-client` in one
    // apply. With a caller-supplied model seam, a composition-root
    // plugin publishes the same pair over the same routes with the
    // caller's client in the seam (see `ModelOverrideLlmPlugin`); the
    // profile selections and readiness probes are untouched.
    if let Some(model) = model {
        registry.register_plugin(
            "llm",
            ModelOverrideLlmPlugin {
                routes: route,
                model_route: route_config.model_route(),
                model: Arc::clone(model),
            },
        );
    } else {
        registry.register_plugin("llm", llm_plugin(route, fallback_model()));
    }
    // The compaction plugin publishes `prax/compactor` in EVERY posture:
    // the agent loop's turn-boundary maintenance resolves it in every
    // boot (auto-compaction), the TUI's `/compact` resolves it too
    // (round 5). The summarizer
    // rides the same model route the agent loop drives, which every
    // boot publishes — the `llm` entry above, or a caller's model
    // override.
    let summarizer = LlmSummarizer {
        ctx: ctx.clone(),
        route: route_config.model_route(),
    };
    registry.register_plugin(
        "compaction",
        CompactionPlugin::new(Arc::new(summarizer), CompactionPolicy::default()),
    );
    // The prompt presents the stack's REAL identity: the principal every
    // admission runs under and the configured workspace directory. The
    // file-derived prompt inputs (workspace instructions, the skill
    // catalogue) gate on the composition's live trust flag — re-read at
    // every step, so an untrusted boot injects nothing the workspace
    // controls and both blocks appear from the first step after /trust.
    let prompt_trust = composition.trust_source();
    let agent_loop = ReactLoopPlugin::new(BackoffPolicy::default())
        .with_identity(
            PrincipalId("operator".to_owned()),
            WorkspaceId(config.workspace.display().to_string()),
        )
        .with_available_skills({
            let skill_catalog = Arc::clone(skill_catalog);
            Arc::new(move || {
                skill_catalog.rescan();
                skill_catalog.summaries()
            })
        })
        .with_prompt_trust(Arc::new(move || {
            prompt_trust.load(std::sync::atomic::Ordering::SeqCst)
        }));
    registry.register_plugin("agent-loop", agent_loop);
    registry.register_plugin("mcp-manager", McpManagerPlugin::new(mcp_servers.to_vec()));
    if config.gateway {
        wire_gateway(
            &mut registry,
            ctx,
            config,
            policy,
            &live_policy,
            &composition,
            trust_seam,
            &route_config.name,
        );
    }
    // Single-plugin swaps apply AFTER the defaults, validated
    // fail-closed before anything spawns: an override naming a key the
    // defaults do not register is a refused boot, never a silently
    // ignored override (or a plugin nobody selects).
    for (key, swap) in overrides {
        if !registry.contains_key(key) {
            return Err(format!(
                "refused boot: plugin_override `{key}` names no registered plugin — \
                 overrides replace one default plugin, they never add one"
            ));
        }
        (swap.register)(&mut registry);
    }
    Ok(registry)
}

/// The tracked mode label for a boot whose workspace nobody trusted:
/// the RESTRICTED posture, until `/trust` swaps the live policy to the
/// trust posture. Deliberately not in [`KNOWN_MODES`] — it names the
/// boot's trust posture, not a switchable mode.
const RESTRICTED_MODE_LABEL: &str = "restricted";

/// The serve-mode-only wiring: the gateway with the runtime mode
/// switch, the live-posture read, and (when the boot carries the seam)
/// the trust lift, all over the boot's
/// [`ModeComposition`](crate::policy::ModeComposition) — the operator's
/// file rules first, then the mode posture, with the trust gate holding
/// in an untrusted workspace (its refusal is the route's 400). Unknown
/// names are the route's 400 too, never a silent no-op. The three seams
/// share ONE tracked mode-name cell, so `GET /v1/mode` can never
/// disagree with what the routes installed; it starts at the boot's
/// honest posture — the resolved initial mode, or the restricted
/// posture in an untrusted workspace. (Compaction is not wired here:
/// it boots in every posture — see `build_registry`.)
#[expect(
    clippy::too_many_arguments,
    reason = "each parameter is one boot fact a gateway seam consumes; \
              grouping them would hide which fact feeds which seam"
)]
fn wire_gateway(
    registry: &mut PluginRegistry,
    ctx: &Context,
    config: &StackConfig,
    policy: &PolicyConfig,
    live_policy: &Arc<LivePolicy>,
    composition: &Arc<crate::policy::ModeComposition>,
    trust_seam: Option<&TrustSeam>,
    route_name: &str,
) {
    let boot_mode = if policy.trusted {
        resolved_initial_mode(config, policy).to_owned()
    } else {
        RESTRICTED_MODE_LABEL.to_owned()
    };
    // The tracked mode name: the one cell the mode switch writes, the
    // trust lift writes, and the status read reads (the same
    // single-cell shape the TUI's status line tracks).
    let tracked = Arc::new(std::sync::Mutex::new(boot_mode));
    let switch_live = Arc::clone(live_policy);
    let mode_switch: Arc<ModeSwitch> = {
        let composition = Arc::clone(composition);
        let tracked = Arc::clone(&tracked);
        Arc::new(move |mode: &str| {
            composition.switch(&switch_live, mode)?;
            mode.clone_into(&mut tracked.lock().expect("tracked mode cell poisoned"));
            Ok(())
        })
    };
    let mode_status: Arc<ModeStatusRead> = {
        let composition = Arc::clone(composition);
        let tracked = Arc::clone(&tracked);
        let route = route_name.to_owned();
        Arc::new(move || ModeStatus {
            mode: tracked.lock().expect("tracked mode cell poisoned").clone(),
            trusted: composition.is_trusted(),
            model: route.clone(),
        })
    };
    let plugin = GatewayPlugin::new(config.token.clone())
        .with_mode_switch(mode_switch)
        .with_mode_status(mode_status);
    // The trust lift exists only when the boot carries its seam — the
    // store path and the launch directory are boot facts, so a boot
    // without them keeps the route's honest 400.
    let plugin = match trust_seam {
        Some(seam) => {
            let ctx = ctx.clone();
            let store = seam.store.clone();
            let launch_dir = seam.launch_dir.clone();
            let tracked = Arc::clone(&tracked);
            plugin.with_trust_switch(Arc::new(move || {
                // `trust_session` is the ONE /trust flow: persist the
                // operator-level record FIRST (a failed write refuses
                // and the session stays restricted), then lift the live
                // policy through the boot's composition.
                let posture = crate::policy::trust_session(&ctx, &store, &launch_dir)?;
                posture.clone_into(&mut tracked.lock().expect("tracked mode cell poisoned"));
                Ok(posture)
            }))
        }
        None => plugin,
    };
    registry.register_plugin("gateway", plugin);
}

/// The boot's sandbox wiring, by the operator's selected mode
/// (`prax.toml [sandbox] mode`, carried in [`SandboxConfig`]):
/// `unconfined` publishes today's honest-unconfined engine unchanged;
/// `bwrap` publishes the bubblewrap engine — preflight evidence PROVES
/// confinement — and re-registers `terminal` with the boot's
/// composition-root wrapper, so the SAME argv the evidence records
/// confines the execution (receipt and enforcement cannot drift).
/// Refusals are loud and pre-spawn: a `bwrap` boot without the binary,
/// and an unknown mode name, fail the boot before anything spawns.
///
/// # Errors
///
/// The refused selections: a `bwrap` boot whose bubblewrap binary is
/// absent, and an unknown mode name.
fn wire_sandbox(
    registry: &mut PluginRegistry,
    config: &StackConfig,
    sandbox: &SandboxConfig,
) -> Result<(), String> {
    match sandbox.mode.as_str() {
        // The default: exactly the boot that always was.
        "unconfined" => {
            registry.register_plugin(
                "sandbox",
                prax_sandbox_linux::SandboxPlugin::unconfined_by_operator(),
            );
        }
        "bwrap" => {
            if !sandbox.bwrap_path.exists() {
                return Err(format!(
                    "refused boot: [sandbox] mode = \"bwrap\" needs the \
                     bubblewrap binary `{}`, which is absent — install \
                     bubblewrap or keep [sandbox] mode = \"unconfined\"",
                    sandbox.bwrap_path.display()
                ));
            }
            let engine = prax_sandbox_linux::BwrapConfig {
                workspace: config.workspace.clone(),
                data_dir: config.data_dir.clone(),
                share_net: sandbox.share_net,
                bwrap_path: sandbox.bwrap_path.clone(),
            };
            registry.register_plugin(
                "sandbox",
                prax_sandbox_linux::BwrapSandboxPlugin::new(engine.clone()),
            );
            // The terminal composition root: plugins never depend on
            // plugins, so the wrap lives HERE — the confined executor
            // replaces the shell engine's publication under the same
            // registry key, and the readiness probes are unchanged.
            registry.register_plugin("terminal", BwrapTerminalPlugin { engine });
        }
        other => {
            return Err(format!(
                "refused boot: [sandbox] mode = \"{other}\" is not a known \
                 mode (known: unconfined, bwrap)"
            ));
        }
    }
    Ok(())
}

/// The terminal composition for bwrap mode: the shell engine in its
/// contract-seam adapter, wrapped in the bubblewrap executor, so every
/// command it is asked to run executes inside the namespace the
/// sandbox engine records as preflight evidence. A composition-root
/// plugin (the [`ModelOverrideLlmPlugin`] pattern): `select` runs in
/// prepare exactly as the sandbox plugin's does, so the argv this
/// plugin confines with is THE ONE argv the evidence carries. A
/// consequence stated rather than hidden: each confined command runs
/// in a FRESH namespace, so the shell engine's persistent cwd/exports
/// reset to the workspace baseline between commands — chain state in
/// one command instead (that freshness is the point).
#[derive(Clone)]
struct BwrapTerminalPlugin {
    /// The engine posture: bind roots, binary, network choice.
    engine: prax_sandbox_linux::BwrapConfig,
}

/// Prepared input: the sealed confined executor.
struct BwrapTerminalInput {
    executor: Arc<prax_sandbox_linux::BwrapExecutor>,
}

impl std::fmt::Debug for BwrapTerminalInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BwrapTerminalInput").finish_non_exhaustive()
    }
}

impl Plugin for BwrapTerminalPlugin {
    type Config = ();
    type Input = BwrapTerminalInput;
    type PrepareError = prax_sandbox_linux::BwrapSandboxPluginError;
    type ApplyError = TerminalPluginError;

    fn prepare(&self, (): ()) -> Result<BwrapTerminalInput, Self::PrepareError> {
        // The same fail-closed selection the sandbox plugin runs:
        // canonical bind roots and the ONE argv, shared with the
        // evidence.
        let service = prax_sandbox_linux::BwrapSandboxService::select(self.engine.clone())
            .map_err(prax_sandbox_linux::BwrapSandboxPluginError)?;
        let shell = Arc::new(TerminalService::with_default_cwd(
            self.engine.workspace.clone(),
        ));
        let inner: Arc<dyn TerminalExecutor> =
            Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor { engine: shell });
        Ok(BwrapTerminalInput {
            executor: Arc::new(prax_sandbox_linux::BwrapExecutor::new(
                inner,
                service.argv().to_vec(),
            )),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(
        &self,
        ctx: Context,
        input: &BwrapTerminalInput,
    ) -> Result<(), Self::ApplyError> {
        // The contract SEAM the command tools resolve, carrying the
        // confined executor (move-and-coerce: `Arc::clone` would infer
        // T before the unsizing coercion and fail to typecheck).
        let executor = Arc::clone(&input.executor);
        let executor: Arc<dyn TerminalExecutor> = executor;
        let _publication = ctx
            .provide(Arc::new(TerminalExecutorService { executor }))
            .map_err(|error| TerminalPluginError(error.to_string()))?;
        Ok(())
    }
}

/// The default llm plugin with one difference: the `prax/model-client`
/// slot carries the caller-supplied [`ModelClient`] instead of the
/// provider's streaming adapter. `prax/llm` still publishes the real
/// provider service over the same routes — informational: no core
/// consumer resolves it, and the boot does not require it — and the
/// route in the seam slot is the same first route the default wiring
/// would carry.
#[derive(Clone)]
struct ModelOverrideLlmPlugin {
    /// The route table backing the `prax/llm` publication.
    routes: Routes,
    /// The default route the seam slot carries.
    model_route: ModelRoute,
    /// The caller's model seam.
    model: Arc<dyn ModelClient>,
}

/// Prepared input: the provider service, sealed before admission.
struct ModelOverrideInput {
    service: Arc<LlmService>,
}

impl std::fmt::Debug for ModelOverrideInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelOverrideInput").finish_non_exhaustive()
    }
}

impl Plugin for ModelOverrideLlmPlugin {
    type Config = ();
    type Input = ModelOverrideInput;
    type PrepareError = LlmPluginError;
    type ApplyError = LlmPluginError;

    fn prepare(&self, (): ()) -> Result<ModelOverrideInput, Self::PrepareError> {
        let service = LlmService::new(self.routes.clone())
            .map_err(|failure| LlmPluginError(failure.message))?;
        Ok(ModelOverrideInput {
            service: Arc::new(service),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let _publication = ctx
            .provide(Arc::clone(&input.service))
            .map_err(|error| LlmPluginError(error.to_string()))?;
        let _model_publication = ctx
            .provide(Arc::new(ModelClientService {
                model: Arc::clone(&self.model),
                route: self.model_route.clone(),
            }))
            .map_err(|error| LlmPluginError(error.to_string()))?;
        Ok(())
    }
}

/// Provider selections in spawn order, keyed by catalogue kind; the
/// `required` set is the catalogue's posture projection, not a hand
/// list. The compaction plugin spawns LAST in a gateway-less boot
/// (publishing the `prax/compactor` slot the TUI's `/compact` resolves)
/// and right before the gateway otherwise — the gateway spawns LAST in
/// serve mode, its apply resolving the driver and the compactor slot.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "one private flag selecting the gateway tail of the profile"
)]
fn profile(gateway: bool) -> TrustedProfile {
    let mut selections = vec![
        selection(ServiceName::SessionPersistence, "persistence"),
        selection(ServiceName::SessionStore, "session"),
        selection(ServiceName::SystemPrompt, "system-prompt"),
        selection(ServiceName::ToolRegistry, "tools"),
        // The permission policy spawns BEFORE the tool executor (the
        // gate is mounted when the executor's service is published).
        // Defense in depth only: the executor resolves the gate at
        // EXECUTE time from the live runtime, so the gate binds even
        // when this order is wrong.
        selection(ServiceName::PermissionPolicy, "permission-policy"),
        // The delegation ceiling rides the same plugin: one apply
        // publishes both, so this selection only names the second
        // service the entry above spawns.
        selection(ServiceName::ChildCeiling, "permission-policy"),
        selection(ServiceName::ToolExecutor, "tool-executor"),
        selection(ServiceName::Approval, "approval"),
        selection(ServiceName::CheckpointPolicy, "checkpoint-policy"),
        selection(ServiceName::AgentRegistry, "agent-registry"),
        selection(ServiceName::TerminalExecutorBridge, "terminal"),
        selection(ServiceName::Llm, "llm"),
        selection(ServiceName::ModelClient, "llm"),
        selection(ServiceName::AgentDriverFactory, "agent-loop"),
        selection(ServiceName::Sandbox, "sandbox"),
        selection(ServiceName::McpManager, "mcp-manager"),
        // The compactor resolves in EVERY posture: the gateway's
        // post-turn maintenance and the TUI's `/compact` both resolve
        // the slot, so the compaction plugin spawns in gateway-less
        // boots too (round 5).
        selection(ServiceName::Compactor, "compaction"),
    ];
    // The posture flag: legal boots pair `gateway: false` with
    // `permissive: true` (the gateway+permissive pairing is refused
    // before this point), so `!gateway` selects the boot requirement.
    let required = required_for_posture(!gateway).to_vec();
    if gateway {
        selections.push(selection(ServiceName::FrontendGateway, "gateway"));
        selections.push(selection(ServiceName::ApprovalDeciderBridge, "gateway"));
    }
    TrustedProfile {
        required,
        selections,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RED (Wave D composition gap): `[llm] fallback_model` parsed and
    /// the provider wire-tested the retry chain at its own seam, but
    /// the boot registered `LlmPlugin::new` WITHOUT the configured
    /// fallback — the feature was dead at the only composition root.
    /// The wiring must hand a configured fallback to the plugin (the
    /// plugin then publishes the retrying `FallbackModelClient` under
    /// `prax/model-client`; the provider's own wire tests prove that
    /// behavior) and leave the plugin untouched when none is set.
    #[test]
    fn a_configured_fallback_model_reaches_the_llm_plugin() {
        let routes = Routes::new(vec![prax_llm_openai_provider::routes::RouteConfig {
            name: "boot-test".to_owned(),
            base_url: "http://127.0.0.1:9".to_owned(),
            api_key_env: "PRAX_BOOT_TEST_KEY".to_owned(),
            model: "boot-test-model".to_owned(),
            flavor: prax_llm_openai_provider::routes::Flavor::OpenAi,
        }]);
        let wired = llm_plugin(routes.clone(), Some("glm-4.6".to_owned()));
        assert!(
            format!("{wired:?}").contains(r#"fallback_model: Some("glm-4.6")"#),
            "the boot wires the configured fallback into the llm plugin: {wired:?}"
        );
        let plain = llm_plugin(routes, None);
        assert!(
            format!("{plain:?}").contains("fallback_model: None"),
            "no configured fallback is the normal single-route boot: {plain:?}"
        );
    }

    #[test]
    fn readiness_probes_cover_every_required_service() {
        // Regression: the probe list omitted services the profile
        // selects (prax/permission-policy among them), so a missing or
        // misnamed selection booted green and only surfaced later as a
        // tool-mount failure. Every required service must be probed,
        // and every probe must map to a required service.
        for (gateway, label) in [(false, "headless"), (true, "serve")] {
            let probes = readiness(gateway);
            let required = profile(gateway).required;
            for service in &required {
                assert!(
                    probes.iter().any(|probe| probe.service == *service),
                    "{label}: no readiness probe for required service {service}"
                );
            }
            assert_eq!(
                probes.len(),
                required.len(),
                "{label}: every probe maps to a required service"
            );
        }
    }

    #[test]
    fn every_readiness_probe_name_is_a_catalogue_row() {
        // Drift proof (single source): the contract catalogue owns the
        // service names. A probe whose name has no catalogue row is
        // exactly the hand-list drift that once let a misnamed selection
        // boot green and only surface later as a tool-mount failure.
        for (gateway, label) in [(false, "headless"), (true, "serve")] {
            for probe_service in readiness(gateway).iter().map(|p| p.service) {
                assert!(
                    prax_contract::service::CATALOGUE
                        .iter()
                        .any(|entry| entry.name == probe_service),
                    "{label}: probe name `{probe_service}` is not a catalogue row"
                );
            }
        }
    }

    /// The posture invariant extends to the mode knob: a serve boot
    /// whose INITIAL mode is permissive is the same refused
    /// listener + auto-approve pairing, reached via the policy config.
    #[tokio::test]
    async fn a_permissive_initial_mode_under_the_gateway_is_refused() {
        let config = StackConfig {
            gateway: true,
            permissive: false,
            workspace: PathBuf::from("/tmp/prax-mode-refusal"),
            data_dir: PathBuf::from("/tmp/prax-mode-refusal/data"),
            port: 0,
            token: None,
        };
        let Err(error) = BootStackBuilder::new(config)
            .with_policy_config(PolicyConfig {
                initial_mode: Some("permissive".to_owned()),
                ..PolicyConfig::default()
            })
            .build()
            .await
        else {
            panic!("gateway + permissive INITIAL mode must refuse to boot");
        };
        assert!(error.contains("permissive"), "names the refusal: {error}");
    }

    /// RED (pd6-trust): an untrusted workspace booted the operator's
    /// full posture — nothing read the `.prax/trusted` marker. A boot
    /// with `PolicyConfig::trusted = false` (what the composition root
    /// computes for a marker-less workspace) carries the RESTRICTED
    /// policy: writes refuse with the trust reason. The trusted boot —
    /// the `Default`, and what a second boot over a `/trust`ed
    /// workspace computes — is unrestricted, exactly as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_boot_is_restricted_and_a_trusted_one_is_not() {
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::policy::Decision;

        let root = std::env::temp_dir().join(format!("prax-trust-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("boot dir");
        let headless = |data: &str| StackConfig {
            gateway: false,
            permissive: true,
            workspace: root.clone(),
            data_dir: root.join(data),
            port: 0,
            token: None,
        };
        let write = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        };

        // Untrusted: the restricted posture, with the trust's own
        // refusal reason on the write (and on the command path).
        let stack = BootStackBuilder::new(headless("data-untrusted"))
            .with_policy_config(PolicyConfig {
                trusted: false,
                ..PolicyConfig::default()
            })
            .build()
            .await
            .expect("the untrusted headless boot");
        let live = stack
            .ctx
            .try_service::<LivePolicy>()
            .expect("the live policy publishes");
        match live.current().decide(&write) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the untrusted boot refuses the write with the trust reason: {reason}"
            ),
            other => panic!("an untrusted boot must refuse the write: {other:?}"),
        }
        stack.host.shutdown().await.expect("the stack shuts down");

        // Trusted (the `Default`, and the posture a second boot over a
        // `/trust`ed workspace computes): unrestricted, as before.
        let stack = BootStackBuilder::new(headless("data-trusted"))
            .build()
            .await
            .expect("the trusted headless boot");
        let live = stack
            .ctx
            .try_service::<LivePolicy>()
            .expect("the live policy publishes");
        assert!(
            matches!(live.current().decide(&write), Decision::Allow),
            "a trusted boot keeps the permissive posture: {:?}",
            live.current().decide(&write)
        );
        stack.host.shutdown().await.expect("the stack shuts down");
        let _ = std::fs::remove_dir_all(&root);
    }
}
