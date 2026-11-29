//! The boot assembly: one builder for the whole stack, shared by the
//! CLI binary, the TUI, and the scenario harness.
//!
//! [`boot_stack`] boots the defaults; [`BootStackBuilder`] is the same
//! assembly with the override point rigs and embedders need — a
//! caller-supplied model seam — without forking the boot internals.

use std::path::PathBuf;
use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_compaction::compact::{CompactionPolicy, CompactionService};
use prax_contract::auth::{PrincipalId, WorkspaceId};
use prax_contract::llm::{ModelClient, ModelClientService};
use prax_contract::terminal::{TerminalExecutor, TerminalExecutorService};
use prax_contract::tool::ToolRegistrySlot;
use prax_contract::turn::TurnDriverSlot;
use prax_durable_react_agent_loop::ReactLoopPlugin;
use prax_durable_react_agent_loop::driver::BackoffPolicy;
use prax_frontend_gateway::http::router;
use prax_frontend_gateway::state::{ModeStatus, ModeStatusRead, ModeSwitch};
use prax_frontend_gateway::{GatewayPlugin, GatewayService};
use prax_llm_openai_provider::LlmPlugin;
use prax_llm_openai_provider::routes::Routes;
use prax_llm_openai_provider::service::LlmService;
use prax_mcp_manager::McpManagerPlugin;
use prax_mcp_manager::McpManagerService;
use prax_mcp_manager::ServerSpec;
use prax_permission_policy::LivePolicy;
use prax_permission_policy::policy::Rule;
use prax_shell::terminal::TerminalService;
use prax_skill::SkillPlugin;
use prax_system_prompt::SystemPromptPlugin;
use prax_tools::Hooks;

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

/// One recorded release step: a name for the failure report plus the
/// closure that frees the resource.
type TeardownStep = (&'static str, Arc<dyn Fn() + Send + Sync>);

/// The boot's ordered teardown list. Every constructed resource that
/// needs an explicit release — the session sink's write leases, the
/// MCP server children, the background task trees, the terminal state
/// directory — is pushed here as a named closure in construction
/// order; [`Teardown::shutdown`] runs them in reverse. A failed boot
/// releases what it built before the error escapes; a lived-in stack
/// releases in the order its construction established.
#[derive(Default)]
pub struct Teardown {
    steps: Vec<TeardownStep>,
}

impl Teardown {
    /// Record one release step, named for the failure report.
    fn push(&mut self, name: &'static str, step: impl Fn() + Send + Sync + 'static) {
        self.steps.push((name, Arc::new(step)));
    }

    /// Tear down deterministically: run every step in reverse insertion
    /// order — the last thing built releases first. The steps are
    /// best-effort releases (a missing directory, an already-dead
    /// child): they cannot fail loudly, so neither does the shutdown.
    pub fn shutdown(self) {
        for (_, step) in self.steps.iter().rev() {
            step();
        }
    }
}

impl std::fmt::Debug for Teardown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Teardown")
            .field("steps", &self.steps.len())
            .finish()
    }
}

/// A fully booted stack. `teardown.shutdown()` when done; when
/// [`StackConfig::gateway`] was set, serve `app` on `listener`.
///
/// The boot's constructed services are handed out as plain fields —
/// consumers take the handles the boot built instead of resolving a
/// service locator.
#[expect(
    missing_debug_implementations,
    reason = "Router is finish_non_exhaustive by design; this is an assembly handle"
)]
pub struct BootedStack {
    /// The session log store behind every durable fact.
    pub sessions: Arc<dyn prax_contract::session::SessionStore>,
    /// The registry of live agents.
    pub agents: Arc<dyn prax_contract::session::AgentRegistry>,
    /// The agent loop's driver: frontends drive whole turns through it.
    pub driver: Arc<dyn prax_contract::turn::TurnDriver>,
    /// The tool registry every provider mounted into.
    pub registry: Arc<dyn prax_contract::tool::ToolRegistry>,
    /// The batch executor behind the loop's dispatches.
    pub executor: Arc<dyn prax_contract::tool::ToolExecutor>,
    /// The self-gated tools' verdict seam over the live policy.
    pub verdicts: Arc<dyn prax_contract::tool::VerdictPolicy>,
    /// The exact-operation approval ledger the guard chains settle through.
    pub approvals: Arc<dyn prax_contract::approval::ApprovalLedger>,
    /// The external-effect ledger every effectful tool settles through.
    pub ledger: Arc<dyn prax_contract::ledger::EffectLedger>,
    /// The swappable live policy the mode/trust switches mutate.
    pub live_policy: Arc<prax_permission_policy::LivePolicy>,
    /// The mode/trust composition the switches run through.
    pub composition: Arc<crate::policy::ModeComposition>,
    /// The model seam the loop (and compaction) ride.
    pub model: Arc<dyn prax_contract::llm::ModelClient>,
    /// The terminal engine the command tools dispatch through.
    pub terminal: Arc<dyn prax_contract::terminal::TerminalExecutor>,
    /// The sandbox preflight — `Some` in every boot posture (the
    /// unconfined engine reports honestly, the bwrap engine proves
    /// confinement); `Option` because hand-built stacks may carry none.
    pub preflight: Option<Arc<dyn prax_contract::sandbox::SandboxPreflight>>,
    /// The tracked background-task registry, when the terminal
    /// composition mounts one (the bwrap engine does not).
    pub background: Option<Arc<dyn prax_contract::background::BackgroundRegistry>>,
    /// The post-turn compactor — `Some` in every boot posture; `Option`
    /// because hand-built stacks may carry none.
    pub compactor: Option<Arc<dyn prax_contract::session::Compactor>>,
    /// The MCP connection manager (its warnings, status, and teardown).
    pub manager: Arc<prax_mcp_manager::McpManagerService>,
    /// The gateway state, when the boot serves.
    pub gateway: Option<Arc<prax_frontend_gateway::state::GatewayState>>,
    /// The live boot context — resolve services from it.
    /// MIGRATION(S10): the locator dies with the last consumer; every
    /// reader below already takes the constructed fields instead.
    pub ctx: Context,
    /// The ordered teardown list; `shutdown()` releases in reverse.
    pub teardown: Teardown,
    /// Where the gateway answers (serve mode only).
    pub addr: Option<std::net::SocketAddr>,
    /// The assembled gateway router (serve mode only).
    pub app: Option<axum::Router>,
    /// The bound listener to hand to `axum::serve` (serve mode only).
    pub listener: Option<tokio::net::TcpListener>,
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

/// The boot assembly with its override points. The defaults reproduce
/// [`boot_stack`] exactly (the function is a thin wrapper over
/// `BootStackBuilder::new(config).build()`); the knobs are additive,
/// each documented for what it is for, and each exists for a proven
/// consumer:
///
/// - [`model_client`](BootStackBuilder::model_client): supply the
///   model seam (`prax/model-client`) yourself — a scripted client for
///   tests, a different provider for an embedded build — without
///   forking the boot. The provider wiring for `prax/llm` stays on the
///   same routes; only the seam the agent loop (and the compaction
///   summarizer) ride is replaced.
/// - [`policy_config`](BootStackBuilder::with_policy_config): carry
///   the operator's policy knobs into the boot (initial permission
///   mode, `prax.toml` rule rows, command-prefix allowlist). Absent,
///   the boot is the posture-default boot it always was.
/// - [`mcp_servers`](BootStackBuilder::with_mcp_servers): carry the
///   operator's configured MCP stdio servers into the boot. Absent or
///   empty, the boot is the zero-server boot it always was.
/// - [`sandbox`](BootStackBuilder::with_sandbox_config): carry the
///   operator's sandbox knobs (the `[sandbox]` confinement mode) into
///   the boot. Absent, the boot is the honest-unconfined boot it
///   always was; `mode = "bwrap"` swaps BOTH the sandbox engine and
///   the terminal composition, and is refused when the binary is
///   absent.
///
/// `build` validates the SAME invariants as [`boot_stack`] (the
/// refused gateway+permissive pairing; every fallible step `?` with
/// the releases registered as they are built) and lands in the SAME
/// fail-closed constructor.
pub struct BootStackBuilder {
    /// What to boot.
    config: StackConfig,
    /// The operator's policy knobs (initial mode, file rules,
    /// command allowlist); `Default` = today's posture defaults.
    policy: PolicyConfig,
    /// The operator's configured MCP stdio servers; empty = the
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
            .finish_non_exhaustive()
    }
}

impl BootStackBuilder {
    /// The default assembly for `config` — exactly what [`boot_stack`]
    /// does.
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

    /// Carry the operator's configured MCP stdio servers into the boot:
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
    /// rig's need: script the model through the REAL boot (every plugin
    /// the shipped constructor builds, fail-closed step order) and
    /// serve turns off the script, or bind a different provider for an
    /// embedded build. `prax/llm` still publishes the provider service over the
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

    /// Boot the configured stack.
    ///
    /// # Errors
    ///
    /// Any refused boot or wiring step, exactly as [`boot_stack`]: the
    /// gateway+permissive posture (via the flag or the initial mode),
    /// a step failure (`boot failed: <step>: …`), and (serve mode) bind
    /// failures — startup problems are operator-facing.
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
            &skill_catalog,
        )
        .await
    }
}

/// Boot the whole stack per `config` — the posture defaults, no policy
/// config. See [`StackConfig`] and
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

/// The flattened boot: one ordered constructor. The steps run in
/// today's spawn order — persistence, session, prompt, tools,
/// permission policy, tool executor, approval, effect ledger, agent
/// registry, terminal, llm, agent loop, sandbox, MCP manager,
/// compaction, then the gateway in the serve posture — each one
/// constructed and published directly (`prepare(())` + `apply`), each
/// fallible step `?`, and every release recorded on the teardown list
/// as the resource is built. After the plugins: the post-boot mounts
/// (builtin tools, skill, the MCP tools, orchestration over the live
/// driver, the control tools) and, in the serve posture, the gateway
/// bind — any failure releases the half-built stack in reverse before
/// the error escapes.
#[expect(
    clippy::too_many_arguments,
    reason = "each parameter is one resolved builder knob; grouping them \
              would trade a flat, documented list for a wrapper type \
              with one construction site"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the fail-closed boot must read as one ordered sequence — \
              split it and the reverse-order teardown story loses its \
              single home"
)]
async fn assemble(
    config: &StackConfig,
    policy: &PolicyConfig,
    mcp_servers: &[ServerSpec],
    hooks: &Hooks,
    sandbox: &SandboxConfig,
    model: Option<&Arc<dyn ModelClient>>,
    trust_seam: Option<&TrustSeam>,
    skill_catalog: &Arc<prax_skill::SkillCatalog>,
) -> Result<BootedStack, String> {
    refused_posture(config, policy)?;
    // The sandbox mode is selected BEFORE anything is constructed, so
    // the refusals (a `bwrap` boot whose binary is absent, an unknown
    // mode name) keep firing before the first publication — exactly
    // where the pre-flight refused them. `Some(engine)` seals the
    // ONE confined-executor argv the terminal step publishes.
    let bwrap = sandbox_preflight(config, sandbox)?;
    // The permission engine the boot builds ONCE and hands to every
    // seam: the executor's gate, the self-gated tools' verdicts, the
    // gateway's mode/trust switches — one `Arc`, so a runtime swap
    // reaches all of them. `boot_policy` composes the resolved initial
    // mode with the operator's file rules; an UNTRUSTED launch
    // directory (absent from the operator-level trust store,
    // `PRAX_TRUST` not `1`) boots the restricted posture instead, with
    // the file rules withheld. The composition every mode/trust seam
    // shares (the operator's RAW file rules — kept even when an
    // untrusted boot withheld them, the post-trust switches reload
    // them — the gateway posture, the trust read) is the second
    // boot-owned handle.
    let live_policy = Arc::new(LivePolicy::with_command_prefixes(
        boot_policy(
            policy.trust(),
            resolved_initial_mode(config, policy),
            &policy.file_rules,
        ),
        policy.command_prefixes.clone(),
    ));
    let composition = Arc::new(crate::policy::ModeComposition::new(
        policy.file_rules.clone(),
        config.gateway,
        policy.trusted,
    ));
    let ctx = Context::new();
    let mut down = Teardown::default();

    // The session log and everything that lives in it: the durable
    // JSONL sink (its cross-process write leases ride the teardown
    // list — the sink outlives every seam, so the release runs at the
    // one point every stack teardown passes through and a second boot
    // over the same data dir in the same process can take the leases),
    // the store over it, and the three engines that audit into the
    // same log.
    let sink: Arc<dyn prax_sessions::core::EventSink> = Arc::new(
        prax_sessions::jsonl::JsonlSink::open(config.data_dir.join("sessions"))
            .map_err(|error| format!("boot failed: persistence: {error}"))?,
    );
    down.push("persistence", {
        let sink = Arc::clone(&sink);
        move || sink.release()
    });
    let sessions: Arc<dyn prax_contract::session::SessionStore> =
        Arc::new(prax_sessions::core::SessionCore::new(Arc::clone(&sink)));
    let approvals: Arc<dyn prax_contract::approval::ApprovalLedger> = Arc::new(
        prax_approval::approval::ApprovalService::new(Arc::clone(&sessions)),
    );
    let ledger: Arc<dyn prax_contract::ledger::EffectLedger> = Arc::new(
        prax_sessions::checkpoint::CheckpointPolicyService::new(Arc::clone(&sessions)),
    );
    let agents: Arc<dyn prax_contract::session::AgentRegistry> = Arc::new(
        prax_agent_registry::AgentRegistryService::new(Arc::clone(&sessions)),
    );
    // The tool runtime: the registry every provider mounts into, and
    // the executor over it — gated at construction by the boot's own
    // live policy (the gate cannot silently miss), with the operator's
    // hooks (empty normalized to none, exactly the hook-less executor).
    let registry: Arc<dyn prax_contract::tool::ToolRegistry> =
        Arc::new(prax_tools::registry::ToolRegistryService::new());
    let operator_hooks = if hooks.is_empty() {
        None
    } else {
        Some(hooks.clone())
    };
    let executor: Arc<dyn prax_contract::tool::ToolExecutor> = {
        let gate = Arc::clone(&live_policy);
        let gate: Arc<dyn prax_contract::tool::PolicyGate> = gate;
        let service = prax_tools::ToolExecutorService::with_gate(Arc::clone(&registry), 4, gate);
        let service = match operator_hooks {
            Some(ref hooks) => service.with_hooks(hooks.clone()),
            None => service,
        };
        Arc::new(service)
    };

    // The fail-closed core: any `?` below releases what was built so
    // far before the error escapes — a half-booted stack never leaks.
    let wired = async {
        // prompt. The tools are built above; their seats follow.
        apply_plugin(&ctx, SystemPromptPlugin::default(), "system-prompt").await?;
        // MIGRATION(S10): the builtin tools' apply resolves the
        // registry (it registers into it); S10 takes the trait.
        // MIGRATION(S9a/S9b): the mcp mount, the skill plugin, the
        // gateway's rewind pair, the orchestration plugin, and the
        // control tools resolve the same seat until their stages.
        let _registry_publication = ctx
            .provide(Arc::new(prax_contract::tool::ToolRegistrySlot {
                registry: Arc::clone(&registry),
            }))
            .map_err(|error| format!("boot failed: tools: {error}"))?;
        // MIGRATION(S9a): the loop's dispatch (S8) and the gateway's
        // rewind route (S9a) resolve the executor seat; the seat dies
        // with the later of the two.
        let _executor_publication = ctx
            .provide(Arc::new(prax_contract::tool::ToolExecutorSlot {
                executor: Arc::clone(&executor),
            }))
            .map_err(|error| format!("boot failed: tool-executor: {error}"))?;

        // The session log's seats: the consumers that have not
        // converted still resolve their seams here.
        // MIGRATION(S10): the builtin tools resolve the session store
        // (todo, rewind), the approval ledger, and the effect ledger —
        // S10 hands them the traits. The session store also serves the
        // loop (MIGRATION(S8)), the gateway (MIGRATION(S9a)), and
        // orchestration + control (MIGRATION(S9b)); the approval
        // ledger also serves the gateway's pending-ask bridge
        // (MIGRATION(S9a)). The seats die with their last reader.
        let _sessions_publication = ctx
            .provide(Arc::new(prax_contract::session::SessionStoreSlot {
                store: Arc::clone(&sessions),
            }))
            .map_err(|error| format!("boot failed: session: {error}"))?;
        let _approvals_publication = ctx
            .provide(Arc::new(prax_contract::approval::ApprovalLedgerSlot {
                ledger: Arc::clone(&approvals),
            }))
            .map_err(|error| format!("boot failed: approval: {error}"))?;
        let _ledger_publication = ctx
            .provide(Arc::new(prax_contract::ledger::EffectLedgerSlot {
                ledger: Arc::clone(&ledger),
            }))
            .map_err(|error| format!("boot failed: checkpoint-policy: {error}"))?;
        // MIGRATION(S9a): the gateway's agent-registry seat — the boot
        // itself carries the registry directly.
        let _agents_publication = ctx
            .provide(Arc::new(prax_contract::session::AgentRegistrySlot {
                registry: Arc::clone(&agents),
            }))
            .map_err(|error| format!("boot failed: agent-registry: {error}"))?;

        // permission-policy: the engine is built above and carried by
        // the boot itself; no publication is needed for it. Its bridges
        // still travel through the context for the consumers that have
        // not converted.
        // MIGRATION(S6/S9b): the executor resolves this gate per batch
        // until S6 wires it at construction; the orchestration plugin's
        // apply resolves it (optionally) until S9b — the publication
        // dies with the later of the two.
        let gate = Arc::clone(&live_policy);
        let gate: Arc<dyn prax_contract::tool::PolicyGate> = gate;
        let _gate_publication = ctx
            .provide(Arc::new(prax_contract::tool::PolicyGateService { gate }))
            .map_err(|error| format!("boot failed: permission-policy: {error}"))?;
        // MIGRATION(S10): the builtin tools' apply still resolves the
        // verdict slot; S10 hands them the trait directly.
        let verdicts = Arc::clone(&live_policy);
        let verdicts: Arc<dyn prax_contract::tool::VerdictPolicy> = verdicts;
        let _verdict_publication = ctx
            .provide(Arc::new(prax_contract::tool::VerdictPolicySlot {
                policy: verdicts,
            }))
            .map_err(|error| format!("boot failed: permission-policy: {error}"))?;

        // terminal: the contract seam the command tools resolve — and,
        // in `bwrap` mode, the confined executor wrapping the shell
        // engine, so the SAME argv the sandbox evidence records
        // confines the execution (receipt and enforcement cannot
        // drift). Both compositions construct the engine directly.
        let (terminal_service, background) = match &bwrap {
            None => {
                let shell = Arc::new(TerminalService::with_default_cwd(config.workspace.clone()));
                let background = Arc::new(prax_shell::background::BackgroundTaskRegistry::new(
                    Arc::clone(&shell),
                ));
                // MIGRATION(S10): the builtin tools' apply resolves the
                // executor seam; S10 takes the trait directly.
                let _executor_publication = ctx
                    .provide(Arc::new(prax_contract::terminal::TerminalExecutorService {
                        executor: Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
                            engine: Arc::clone(&shell),
                        }),
                    }))
                    .map_err(|error| format!("boot failed: terminal: {error}"))?;
                // MIGRATION(S10): the builtin tools resolve the
                // background registry (`run_in_background`,
                // `task_output`); S10 takes the trait directly.
                let registry = Arc::clone(&background);
                let registry: Arc<dyn prax_contract::background::BackgroundRegistry> = registry;
                let _background_publication = ctx
                    .provide(Arc::new(
                        prax_contract::background::BackgroundRegistrySlot { registry },
                    ))
                    .map_err(|error| format!("boot failed: terminal: {error}"))?;
                (shell, Some(background))
            }
            Some(engine) => {
                let service = prax_sandbox_linux::BwrapSandboxService::select(engine.clone())
                    .map_err(|error| format!("boot failed: terminal: {error:?}"))?;
                let shell = Arc::new(TerminalService::with_default_cwd(engine.workspace.clone()));
                // Move-and-coerce: `Arc::clone` would infer T before the
                // unsizing coercion and fail to typecheck.
                let inner: Arc<dyn TerminalExecutor> =
                    Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
                        engine: Arc::clone(&shell),
                    });
                let executor: Arc<dyn TerminalExecutor> = Arc::new(
                    prax_sandbox_linux::BwrapExecutor::new(inner, service.argv().to_vec()),
                );
                // MIGRATION(S10): as above — the builtin tools resolve
                // the executor seam until S10.
                let _publication = ctx
                    .provide(Arc::new(TerminalExecutorService { executor }))
                    .map_err(|error| format!("boot failed: terminal: {error}"))?;
                (shell, None)
            }
        };
        down.push("terminal", {
            let shell = Arc::clone(&terminal_service);
            move || shell.release()
        });
        // The background-task trees: the concrete registry the terminal
        // composition published — its sweep (the Drop body) kills every
        // running task tree at the ordered teardown point. The bwrap
        // composition publishes no background slot, so nothing to sweep.
        if let Some(registry) = background {
            down.push("background", move || registry.release());
        }

        // llm: the provider publishes `prax/llm` AND `prax/model-client`
        // in one apply. With a caller-supplied model seam, the same pair
        // over the same routes carries the caller's client in the seam
        // (the provider resolves routes by name inside each request;
        // the caller cannot invent one).
        let route_config = route_config();
        let route = Routes::new(vec![route_config.clone()]);
        match model {
            None => apply_plugin(&ctx, llm_plugin(route, fallback_model()), "llm").await?,
            Some(model) => {
                let service = LlmService::new(route)
                    .map_err(|failure| format!("boot failed: llm prepare: {}", failure.message))?;
                let _llm_publication = ctx
                    .provide(Arc::new(service))
                    .map_err(|error| format!("boot failed: llm: {error}"))?;
                let _model_publication = ctx
                    .provide(Arc::new(ModelClientService {
                        model: Arc::clone(model),
                        route: route_config.model_route(),
                    }))
                    .map_err(|error| format!("boot failed: llm: {error}"))?;
            }
        }
        // The model handle the summarizer (and the booted stack) ride:
        // the seam the llm step published, with the route it carries.
        // MIGRATION(S7): the llm plugin dies and the model client is
        // constructed directly above.
        let model_service = ctx
            .try_service::<prax_contract::llm::ModelClientService>()
            .map_err(|error| format!("boot failed: llm: {error}"))?;
        let model = Arc::clone(&model_service.model);
        let model_route = model_service.route.clone();

        // agent-loop: the stack's REAL identity — the principal every
        // admission runs under and the configured workspace directory.
        // The file-derived prompt inputs (workspace instructions, the
        // skill catalogue) gate on the composition's live trust flag —
        // re-read at every step, so an untrusted boot injects nothing
        // the workspace controls and both blocks appear from the first
        // step after /trust.
        let prompt_trust = composition.trust_source();
        // The compactor is built BEFORE the loop that consumes it: the
        // driver carries it as a constructor argument, so the wiring
        // cannot silently miss. It serves every posture — the loop's
        // turn-boundary maintenance consults it in every boot, the
        // TUI's `/compact` and the gateway's manual route too. The
        // summarizer rides the same model route the agent loop drives,
        // which the `llm` step above published (or the caller's model
        // override carries).
        let summarizer = LlmSummarizer {
            model: Arc::clone(&model),
            route: model_route,
        };
        let compactor: Arc<dyn prax_contract::session::Compactor> = Arc::new(
            CompactionService::new(Arc::new(summarizer), CompactionPolicy::default()),
        );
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
            }))
            .with_compactor(Some(Arc::clone(&compactor)));
        apply_plugin(&ctx, agent_loop, "agent-loop").await?;

        // sandbox: the preflight the command tool consults before every
        // dispatch — `unconfined` reports honestly, `bwrap` PROVES
        // confinement (the argv the terminal composition sealed above
        // is the one this engine confines with). Both engines are
        // constructed directly.
        let preflight: Arc<dyn prax_contract::sandbox::SandboxPreflight> = match &bwrap {
            None => Arc::new(prax_sandbox_linux::SandboxService::unconfined_by_operator()),
            Some(engine) => Arc::new(
                prax_sandbox_linux::BwrapSandboxService::select(engine.clone())
                    .map_err(|error| format!("boot failed: sandbox: {error:?}"))?,
            ),
        };
        // MIGRATION(S10): the builtin tools' apply resolves the seat;
        // S10 takes the trait directly.
        let _preflight_publication = ctx
            .provide(Arc::new(prax_contract::sandbox::SandboxPreflightSlot {
                preflight,
            }))
            .map_err(|error| format!("boot failed: sandbox: {error}"))?;

        // mcp-manager: each configured server spawns and handshakes in
        // this apply; one that fails to start is dropped with a printed
        // warning (mount_mcp surfaces the warnings post-mount).
        apply_plugin(
            &ctx,
            McpManagerPlugin::new(mcp_servers.to_vec()),
            "mcp-manager",
        )
        .await?;
        // MIGRATION(S9a): the mcp-manager plugin dies and the manager is
        // constructed directly (this read only registers its release).
        let manager = ctx
            .try_service::<McpManagerService>()
            .map_err(|_| "boot failed: mcp-manager: the manager did not publish".to_owned())?;
        down.push("mcp-manager", move || manager.release());

        // MIGRATION(S9a): the same compactor the loop already carries,
        // seated for the gateway plugin's apply — its manual compact
        // route resolves the slot. S9a builds the gateway state in the
        // composition root and deletes this seat.
        let _compactor_publication = ctx
            .provide(Arc::new(prax_contract::session::CompactorSlot {
                compactor: Arc::clone(&compactor),
            }))
            .map_err(|error| format!("boot failed: compaction: {error}"))?;

        // gateway (serve posture only): the runtime mode switch, the
        // live-posture read, and — when the boot carries the seam — the
        // trust lift, all over the boot's composition, sharing ONE
        // tracked mode-name cell so `GET /v1/mode` can never disagree
        // with what the routes installed. The gateway runs LAST: its
        // apply resolves the driver and the compactor slot.
        if config.gateway {
            let boot_mode = if policy.trusted {
                resolved_initial_mode(config, policy).to_owned()
            } else {
                RESTRICTED_MODE_LABEL.to_owned()
            };
            let tracked = Arc::new(std::sync::Mutex::new(boot_mode));
            let switch_live = Arc::clone(&live_policy);
            let mode_switch: Arc<ModeSwitch> = {
                let composition = Arc::clone(&composition);
                let tracked = Arc::clone(&tracked);
                Arc::new(move |mode: &str| {
                    composition.switch(&switch_live, mode)?;
                    mode.clone_into(&mut tracked.lock().expect("tracked mode cell poisoned"));
                    Ok(())
                })
            };
            let mode_status: Arc<ModeStatusRead> = {
                let composition = Arc::clone(&composition);
                let tracked = Arc::clone(&tracked);
                let route = route_config.name.clone();
                Arc::new(move || ModeStatus {
                    mode: tracked.lock().expect("tracked mode cell poisoned").clone(),
                    trusted: composition.is_trusted(),
                    model: route.clone(),
                })
            };
            let plugin = GatewayPlugin::new(config.token.clone())
                .with_mode_switch(mode_switch)
                .with_mode_status(mode_status);
            // The trust lift exists only when the boot carries its seam
            // — the store path and the launch directory are boot facts,
            // so a boot without them keeps the route's honest 400.
            let plugin = match trust_seam {
                Some(seam) => {
                    let live = Arc::clone(&live_policy);
                    let composition = Arc::clone(&composition);
                    let store = seam.store.clone();
                    let launch_dir = seam.launch_dir.clone();
                    let tracked = Arc::clone(&tracked);
                    plugin.with_trust_switch(Arc::new(move || {
                        // `trust_session` is the ONE /trust flow: persist
                        // the operator-level record FIRST (a failed write
                        // refuses and the session stays restricted), then
                        // lift the live policy through the composition.
                        let posture =
                            crate::policy::trust_session(&live, &composition, &store, &launch_dir)?;
                        posture
                            .clone_into(&mut tracked.lock().expect("tracked mode cell poisoned"));
                        Ok(posture)
                    }))
                }
                None => plugin,
            };
            apply_plugin(&ctx, plugin, "gateway").await?;
        }

        // Post-boot mounting, in order: the builtin tools (after the
        // gateway, when present, so the decider bridge resolves), then
        // skill, then the MCP tools, then the orchestration plugin
        // built over the live driver.
        // MIGRATION(S8): the agent-loop plugin dies; the driver (and
        // its runner half) come from the constructed driver directly.
        let driver = ctx
            .try_service::<TurnDriverSlot>()
            .map_err(|error| format!("boot failed: agent-loop: {error}"))?;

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

        // The delegation tools bind the policy gate themselves — the
        // plugin resolves `prax/policy-gate` from this context.
        let orchestration =
            prax_orchestration::OrchestrationPlugin::new(Arc::clone(&driver.runner));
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
            // MIGRATION(S9a): the gateway plugin dies and the state is
            // constructed directly.
            let gateway = ctx
                .try_service::<GatewayService>()
                .map_err(|error| format!("boot failed: gateway: {error}"))?;
            let app = router(Arc::clone(&gateway.state)).inner;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", config.port))
                .await
                .map_err(|error| format!("cannot bind 127.0.0.1:{}: {error}", config.port))?;
            let addr = listener
                .local_addr()
                .map_err(|error| format!("bound address unreadable: {error}"))?;
            bound = (Some(addr), Some(app), Some(listener));
        }
        Ok::<_, String>((bound, Arc::clone(&live_policy), Arc::clone(&composition)))
    }
    .await;
    let ((addr, app, listener), live_policy, composition) = match wired {
        Ok(bound) => bound,
        Err(error) => {
            // The half-built stack releases in reverse before the error
            // escapes — the teardown steps are best-effort and cannot
            // fail loudly.
            down.shutdown();
            return Err(error);
        }
    };
    // The booted stack's handles: the services the steps above
    // constructed, taken out of the context once every publication
    // exists. A missing publication is a boot error here — the step
    // that needed it built nothing to hand over. Every read is
    // interim: the MIGRATION tag names the stage whose constructor
    // replaces it.
    // MIGRATION(S8): the agent-loop plugin dies and the driver is
    // constructed directly.
    let driver = ctx
        .try_service::<prax_contract::turn::TurnDriverSlot>()
        .map_err(|error| format!("boot failed: agent-loop: {error}"))?;
    // MIGRATION(S10): the builtin tools are the slot's last reader;
    // S10 hands them the trait and the stack reads the live policy
    // directly.
    let verdicts = ctx
        .try_service::<prax_contract::tool::VerdictPolicySlot>()
        .map_err(|error| format!("boot failed: permission-policy: {error}"))?;
    // MIGRATION(S10): the seat's last reader is the builtin tools'
    // apply; S10 wires the executor into the stack directly.
    let terminal = ctx
        .try_service::<prax_contract::terminal::TerminalExecutorService>()
        .map_err(|error| format!("boot failed: terminal: {error}"))?;
    // MIGRATION(S9a): the mcp-manager plugin dies and the manager is
    // constructed directly.
    let manager = ctx
        .try_service::<prax_mcp_manager::McpManagerService>()
        .map_err(|error| format!("boot failed: mcp-manager: {error}"))?;
    // MIGRATION(S7): the llm plugin dies and the model client is
    // constructed directly.
    let model_service = ctx
        .try_service::<prax_contract::llm::ModelClientService>()
        .map_err(|error| format!("boot failed: llm: {error}"))?;
    let model = Arc::clone(&model_service.model);
    // The posture-conditional seams: absent where the composition
    // mounts nothing (bwrap ships no background door).
    // MIGRATION(S4): the terminal plugin dies and the registry is
    // constructed directly (None under bwrap, as today).
    let background = ctx
        .try_service::<prax_contract::background::BackgroundRegistrySlot>()
        .ok()
        .map(|slot| Arc::clone(&slot.registry));
    // MIGRATION(S4): the sandbox plugins die and the engine is
    // constructed directly.
    let preflight = ctx
        .try_service::<prax_contract::sandbox::SandboxPreflightSlot>()
        .ok()
        .map(|slot| Arc::clone(&slot.preflight));
    // MIGRATION(S9a): reads the seat the gateway's compact route uses;
    // S9a deletes the seat and hands the constructed compactor out.
    let compactor = ctx
        .try_service::<prax_contract::session::CompactorSlot>()
        .ok()
        .map(|slot| Arc::clone(&slot.compactor));
    // MIGRATION(S9a): the gateway plugin dies and the state is
    // constructed directly.
    let gateway = ctx
        .try_service::<GatewayService>()
        .ok()
        .map(|service| Arc::clone(&service.state));
    Ok(BootedStack {
        sessions,
        agents,
        driver: Arc::clone(&driver.driver),
        registry,
        executor,
        verdicts: Arc::clone(&verdicts.policy),
        approvals,
        ledger,
        live_policy,
        composition,
        model,
        terminal: Arc::clone(&terminal.executor),
        preflight,
        background,
        compactor,
        manager,
        gateway,
        ctx,
        teardown: down,
        addr,
        app,
        listener,
    })
}

/// The tracked mode label for a boot whose workspace nobody trusted:
/// the RESTRICTED posture, until `/trust` swaps the live policy to the
/// trust posture. Deliberately not in [`KNOWN_MODES`] — it names the
/// boot's trust posture, not a switchable mode.
const RESTRICTED_MODE_LABEL: &str = "restricted";

/// Run one plugin's lifecycle directly — `prepare(())`, then `apply` —
/// the constructor the composition root runs in its step order.
/// `step` names the plugin in the operator-facing failure.
///
/// # Errors
///
/// The step's prepare or apply failure, as `boot failed: <step>: …`.
async fn apply_plugin<P>(ctx: &Context, plugin: P, step: &'static str) -> Result<(), String>
where
    P: cordis_core::Plugin<Config = ()>,
    P::PrepareError: std::fmt::Debug,
    P::ApplyError: std::fmt::Debug,
{
    let input = plugin
        .prepare(())
        .map_err(|error| format!("boot failed: {step} prepare: {error:?}"))?;
    plugin
        .apply(ctx.clone(), &input)
        .await
        .map_err(|error| format!("boot failed: {step}: {error:?}"))
}

/// The sandbox mode selection, taken before anything is constructed:
/// `unconfined` is the default boot; `bwrap` refuses loudly when the
/// bubblewrap binary is absent and otherwise seals the engine config —
/// the ONE argv the terminal composition confines with; an unknown
/// mode name refuses; the strings are unchanged from the registry
/// build they replaced.
///
/// # Errors
///
/// The refused selections: a `bwrap` boot whose bubblewrap binary is
/// absent, and an unknown mode name.
fn sandbox_preflight(
    config: &StackConfig,
    sandbox: &SandboxConfig,
) -> Result<Option<prax_sandbox_linux::BwrapConfig>, String> {
    match sandbox.mode.as_str() {
        // The default: exactly the boot that always was.
        "unconfined" => Ok(None),
        "bwrap" => {
            if !sandbox.bwrap_path.exists() {
                return Err(format!(
                    "refused boot: [sandbox] mode = \"bwrap\" needs the \
                     bubblewrap binary `{}`, which is absent — install \
                     bubblewrap or keep [sandbox] mode = \"unconfined\"",
                    sandbox.bwrap_path.display()
                ));
            }
            Ok(Some(prax_sandbox_linux::BwrapConfig {
                workspace: config.workspace.clone(),
                data_dir: config.data_dir.clone(),
                share_net: sandbox.share_net,
                bwrap_path: sandbox.bwrap_path.clone(),
            }))
        }
        other => Err(format!(
            "refused boot: [sandbox] mode = \"{other}\" is not a known \
             mode (known: unconfined, bwrap)"
        )),
    }
}

/// The MCP mount: the manager's boot warnings reach the operator (a
/// configured server that failed to start is dropped — visibly, never
/// silently; an empty server list warns nothing), then its tools
/// register through the SAME registry slot as every other provider.
/// The manager's connections opened during the plugin phase, so the
/// registration is a pure snapshot push — and a refusal fails the
/// boot (fail-closed), never a silently missing tool.
fn mount_mcp(ctx: &Context) -> Result<(), String> {
    // MIGRATION(S9a): both reads die with their plugins — the manager
    // and the registry are constructed directly by then.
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
        let live = &stack.live_policy;
        match live.current().decide(&write) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the untrusted boot refuses the write with the trust reason: {reason}"
            ),
            other => panic!("an untrusted boot must refuse the write: {other:?}"),
        }
        stack.teardown.shutdown();

        // Trusted (the `Default`, and the posture a second boot over a
        // `/trust`ed workspace computes): unrestricted, as before.
        let stack = BootStackBuilder::new(headless("data-trusted"))
            .build()
            .await
            .expect("the trusted headless boot");
        let live = &stack.live_policy;
        assert!(
            matches!(live.current().decide(&write), Decision::Allow),
            "a trusted boot keeps the permissive posture: {:?}",
            live.current().decide(&write)
        );
        stack.teardown.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
