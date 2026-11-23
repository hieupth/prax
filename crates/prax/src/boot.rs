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
use prax_contract::terminal::TerminalExecutorService;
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
use prax_frontend_gateway::{GatewayPlugin, GatewayService};
use prax_llm_openai_provider::routes::Routes;
use prax_llm_openai_provider::service::LlmService;
use prax_llm_openai_provider::{LlmPlugin, LlmPluginError};
use prax_mcp_manager::McpManagerPlugin;
use prax_mcp_manager::McpManagerService;
use prax_permission_policy::PermissionPlugin;
use prax_sessions::core::SessionPersistenceService;
use prax_sessions::{CheckpointPolicyPlugin, PersistencePlugin, SessionPlugin};
use prax_shell::terminal_plugin::TerminalPlugin;
use prax_skill::SkillPlugin;
use prax_system_prompt::SystemPromptPlugin;
use prax_tools::ToolExecutorPlugin;
use prax_tools::registry_plugin::ToolsPlugin;
use serde::de::DeserializeOwned;

use crate::config::route_config;
use crate::policy::{permissive_policy, serve_policy};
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
    /// Mount the heuristic step selector on the agent loop.
    pub selector: bool,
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
            .field("selector", &self.selector)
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

impl std::fmt::Debug for PluginOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginOverride").finish_non_exhaustive()
    }
}

/// The boot assembly with its override points. The defaults reproduce
/// [`boot_stack`] exactly (the function is a thin wrapper over
/// `BootStackBuilder::new(config).build()`); the overrides are
/// additive, each documented for what it is for, and there are only
/// two — a third would need a proven consumer first:
///
/// - [`model_client`](BootStackBuilder::model_client): supply the
///   model seam (`prax/model-client`) yourself — a scripted client for
///   tests, a different provider for an embedded build — without
///   forking the boot. The provider wiring for `prax/llm` stays on the
///   same routes; only the seam the agent loop (and the compaction
///   summarizer) resolve is replaced.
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
    /// The caller-supplied model seam, if any.
    model: Option<Arc<dyn ModelClient>>,
    /// Pending single-plugin swaps, keyed by registry key (a repeated
    /// key keeps the last one).
    overrides: BTreeMap<String, PluginOverride>,
}

impl std::fmt::Debug for BootStackBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootStackBuilder")
            .field("config", &self.config)
            .field("model_client", &self.model.is_some())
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
            model: None,
            overrides: BTreeMap::new(),
        }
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

    /// Swap ONE registered plugin before boot. `name` is the plugin's
    /// registry key (as used by the profile selections — `"llm"`,
    /// `"system-prompt"`, `"gateway"`, …); `plugin` is the replacement,
    /// which must publish the same services the default published (the
    /// profile selections and readiness probes are unchanged and still
    /// enforced). Typical test use: a fake gateway or a variant plugin.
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
    /// gateway+permissive posture, an override naming a plugin the
    /// defaults do not register, boot/readiness failures, and (serve
    /// mode) bind failures — startup problems are operator-facing.
    ///
    /// # Panics
    ///
    /// Panics if the builtin or skill plugin's prepare step fails — both
    /// are infallible by construction (unit-config prepare).
    pub async fn build(self) -> Result<BootedStack, String> {
        assemble(&self.config, self.model.as_ref(), &self.overrides).await
    }
}

/// Boot the whole stack per `config`. See [`StackConfig`].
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

/// The boot transaction, parameterized by the builder's overrides.
/// `boot_stack` runs it with no overrides at all.
async fn assemble(
    config: &StackConfig,
    model: Option<&Arc<dyn ModelClient>>,
    overrides: &BTreeMap<String, PluginOverride>,
) -> Result<BootedStack, String> {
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
    let ctx = Context::new();
    let registry = build_registry(config, &ctx, model, overrides)?;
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

    // Everything past `Host::boot` stays inside the fail-closed boot
    // transaction: any failure here tears the host down in reverse
    // spawn order before the error escapes — a half-booted stack never
    // leaks live fibers (dropping a `Host` does not tear it down).
    let wired = async {
        // Post-boot mounting, in order: the builtin tools (after the
        // gateway, when present, so the decider bridge resolves), then
        // skill, then the orchestration plugin built over the live
        // driver.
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

        let skill = SkillPlugin::new(config.workspace.clone());
        let skill_input = skill.prepare(()).expect("skill prepare is infallible");
        skill
            .apply(ctx.clone(), &skill_input)
            .await
            .map_err(|error| format!("skill failed: {error:?}"))?;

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
        // the asking tool resolves `prax/approval-ledger`; any approval
        // engine that publishes it is a valid provider.
        probe::<ApprovalLedgerSlot>(ServiceName::Approval),
        // The effect-ledger SEAM, never the checkpoint engine's concrete
        // type: the effectful tools resolve `prax/effect-ledger`.
        probe::<EffectLedgerSlot>(ServiceName::CheckpointPolicy),
        // The verdict-policy SEAM, never the policy engine's concrete
        // type: self-gated tools resolve `prax/verdict-policy`.
        probe::<VerdictPolicySlot>(ServiceName::PermissionPolicy),
        // The child-ceiling SEAM the wiring below resolves to bound
        // delegation: any engine implementing the contract traits is a
        // valid ceiling, not just the shipped policy.
        probe::<ChildCeilingSlot>(ServiceName::ChildCeilingBridge),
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
        // concrete type: the command tool preflights through
        // `prax/sandbox-preflight`, so an alternative confinement engine
        // publishing only it boots through `plugin_override`.
        probe::<SandboxPreflightSlot>(ServiceName::Sandbox),
        // prax/mcp-manager keeps the concrete probe: M1 is zero-server —
        // no contract seam exists (configure is refused), so the manager
        // is the deliverable itself, not a seam behind a consumer.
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

fn build_registry(
    config: &StackConfig,
    ctx: &Context,
    model: Option<&Arc<dyn ModelClient>>,
    overrides: &BTreeMap<String, PluginOverride>,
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
    registry.register_plugin(
        "permission-policy",
        PermissionPlugin::new(if config.permissive {
            permissive_policy()
        } else {
            serve_policy()
        }),
    );
    registry.register_plugin("tool-executor", ToolExecutorPlugin::new(4));
    registry.register_plugin(
        "sandbox",
        prax_sandbox_linux::SandboxPlugin::unconfined_by_operator(),
    );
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
        registry.register_plugin("llm", LlmPlugin::new(route));
    }
    // The prompt presents the stack's REAL identity: the principal every
    // admission runs under and the configured workspace directory.
    let mut agent_loop = ReactLoopPlugin::new(BackoffPolicy::default()).with_identity(
        PrincipalId("operator".to_owned()),
        WorkspaceId(config.workspace.display().to_string()),
    );
    if config.selector {
        agent_loop = agent_loop.with_step_selector(Arc::new(
            prax_tool_selector_cactus::selector::ToolSelectorService::new(Some(Arc::new(
                prax_tool_selector_cactus::selector::HeuristicSelector { floor: 3 },
            ))),
        ));
    }
    registry.register_plugin("agent-loop", agent_loop);
    registry.register_plugin("mcp-manager", McpManagerPlugin);
    if config.gateway {
        // The compaction summarizer rides the same model route the
        // agent loop uses (the host owns the model route, so it supplies
        // the summarizer to the plugin by constructor). The plugin
        // publishes the compactor under `prax/compactor`; the gateway
        // resolves that slot, so it spawns AFTER this entry.
        let summarizer = LlmSummarizer {
            ctx: ctx.clone(),
            route: route_config.model_route(),
        };
        registry.register_plugin(
            "compaction",
            CompactionPlugin::new(Arc::new(summarizer), CompactionPolicy::default()),
        );
        registry.register_plugin("gateway", GatewayPlugin::new(config.token.clone()));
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
/// list. The gateway spawns LAST — its apply resolves the driver and the
/// optional compactor — and publishes both its slots; the compaction
/// plugin spawns right before it, for the gateway to resolve.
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
        selection(ServiceName::ChildCeilingBridge, "permission-policy"),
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
    ];
    // The posture flag: legal boots pair `gateway: false` with
    // `permissive: true` (the gateway+permissive pairing is refused
    // before this point), so `!gateway` selects the boot requirement.
    let required = required_for_posture(!gateway).to_vec();
    if gateway {
        selections.push(selection(ServiceName::Compactor, "compaction"));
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
}
