//! prax — the composition root: one boot for the whole stack, shared by
//! the CLI binary, the TUI, and the scenario harness.
//!
//! # What this crate is
//!
//! - [`boot_stack`]: the single assembly point — plugin registry, trusted
//!   profile, readiness probes, post-boot tool mounting (builtin tools,
//!   skill, orchestration), and (when asked) the gateway HTTP listener
//! - [`StackConfig`]: what to boot — gateway on/off, policy posture,
//!   selector on/off, workspace and data dirs, port
//! - [`load_config`]: `prax.toml` + environment overrides
//! - the crate is also the facade: `prax::core` and `prax::contract`
//!
//! # How to check this crate
//!
//! ```text
//! cargo run -p prax            # serve mode: full stack + gateway
//! cargo run -p prax -- --turn "…"   # one headless turn, no gateway
//! cargo test --workspace
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_agent_registry::AgentRegistryPlugin;
use prax_agent_registry::registry::AgentRegistryService;
use prax_approval::ApprovalPlugin;
use prax_approval::approval::ApprovalService;
use prax_compaction::compact::{CompactionPolicy, CompactionService};
use prax_contract::llm::ModelClientService;
use prax_contract::orchestration::ChildTurnRunner;
use prax_contract::session::Summarizer;
use prax_contract::terminal::TerminalExecutorService;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;
use prax_durable_react_agent_loop::driver::BackoffPolicy;
use prax_durable_react_agent_loop::{ReactDriverService, ReactLoopPlugin};
use prax_frontend_gateway::http::router;
use prax_frontend_gateway::{GatewayPlugin, GatewayService};
use prax_llm_openai_provider::LlmPlugin;
use prax_llm_openai_provider::routes::{RouteConfig, Routes};
use prax_mcp_manager::McpManagerPlugin;
use prax_orchestration::engine::{EngineConfig, WorkflowEngine};
use prax_orchestration::in_process::InProcessExecutor;
use prax_orchestration::manager::{Budget, SubagentManagerService};
use prax_orchestration::run::WorkflowService;
use prax_orchestration::subagents::ChildExecutor;
use prax_orchestration::task_tool::TaskTool;
use prax_orchestration::workflow_tool::WorkflowTool;
use prax_permission_policy::PermissionPlugin;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::SessionCore;
use prax_sessions::{CheckpointPolicyPlugin, PersistencePlugin, SessionPlugin};
use prax_shell::terminal_plugin::TerminalPlugin;
use prax_skill::SkillPlugin;
use prax_system_prompt::SystemPromptPlugin;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::ToolExecutorPlugin;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;
use prax_tools::registry_plugin::ToolsPlugin;

pub use prax_contract as contract;
pub use prax_core as core;

/// What to boot. The CLI serves the full stack; `--turn`, the TUI, and
/// the scenario harness boot headless variants through the same call.
#[derive(Debug, Clone)]
pub struct StackConfig {
    /// Boot the frontend gateway (HTTP + SSE on `port`) — the serve
    /// posture. When off, nothing listens and `ask` verdicts have no
    /// decider, so pair it with the permissive policy.
    pub gateway: bool,
    /// `builtin/run` asks a human (serve posture, decider = gateway);
    /// permissive allows it (headless turns, tests).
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
    let ctx = Context::new();
    let registry = build_registry(config, &ctx);
    let profile = profile(config.gateway);
    let host = Host::boot(
        &ctx,
        &profile,
        &registry,
        prax_contract::service::KNOWN_SERVICES,
        vec![
            ReadinessProbe::published::<SessionCore>("prax/session-store"),
            ReadinessProbe::published::<SystemPromptService>("prax/system-prompt"),
            ReadinessProbe::published::<ToolRegistryService>("prax/tool-registry"),
            ReadinessProbe::published::<ToolExecutorService>("prax/tool-executor"),
            ReadinessProbe::published::<ApprovalService>("prax/approval"),
            ReadinessProbe::published::<CheckpointPolicyService>("prax/checkpoint-policy"),
            ReadinessProbe::published::<AgentRegistryService>("prax/agent-registry"),
            ReadinessProbe::published::<TerminalExecutorService>("prax/terminal-executor"),
            ReadinessProbe::published::<ModelClientService>("prax/model-client"),
            ReadinessProbe::published::<ReactDriverService>("prax/agent-driver-factory"),
        ],
    )
    .await
    .map_err(|error| format!("boot failed: {error:?}"))?;

    // Post-boot mounting, in order: the builtin tools (after the
    // gateway, when present, so the decider bridge resolves), then
    // skill, then the orchestration tools built over the live driver.
    let sessions = ctx
        .try_service::<SessionCore>()
        .map_err(|error| format!("session store unavailable: {error}"))?;
    let driver = ctx
        .try_service::<ReactDriverService>()
        .map_err(|error| format!("driver unavailable: {error}"))?;
    let tool_registry = ctx
        .try_service::<ToolRegistryService>()
        .map_err(|error| format!("tool registry unavailable: {error}"))?;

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

    mount_orchestration(&tool_registry, &sessions, &driver.runner)?;

    let mut booted = BootedStack {
        ctx: ctx.clone(),
        host,
        addr: None,
        app: None,
        listener: None,
    };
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
        booted.addr = Some(addr);
        booted.app = Some(app);
        booted.listener = Some(listener);
    }
    Ok(booted)
}

/// The `task` and `workflow` delegation tools, built over the live
/// driver (children run in-process through the shared runner).
fn mount_orchestration(
    registry: &ToolRegistryService,
    sessions: &Arc<SessionCore>,
    child_runner: &Arc<dyn ChildTurnRunner>,
) -> Result<(), String> {
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(sessions)));
    let child_executor: Arc<dyn ChildExecutor> = Arc::new(InProcessExecutor::new(
        Arc::clone(sessions),
        Arc::clone(child_runner),
    ));
    registry
        .register(Arc::new(TaskTool::new(
            Arc::clone(&manager),
            Arc::clone(&child_executor),
            1,
            Budget::default(),
        )))
        .map_err(|error| error.to_string())?;
    let runs = Arc::new(WorkflowService::new(Arc::clone(sessions)));
    let engine = Arc::new(WorkflowEngine::new(
        runs,
        manager,
        child_executor,
        EngineConfig::default(),
    ));
    registry
        .register(Arc::new(WorkflowTool::new(engine)))
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn build_registry(config: &StackConfig, ctx: &Context) -> PluginRegistry {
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
    registry.register_plugin("llm", LlmPlugin::new(route));
    let mut agent_loop = ReactLoopPlugin::new(BackoffPolicy::default());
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
        // agent loop uses; the gateway owns compaction (contract §4).
        let summarizer = LlmSummarizer {
            ctx: ctx.clone(),
            route: route_config.model_route(),
        };
        let compaction = CompactionService::new(Arc::new(summarizer), CompactionPolicy::default());
        registry.register_plugin("gateway", GatewayPlugin::new(Some(Arc::new(compaction))));
    }
    registry
}

/// (service, plugin) pairs in spawn order. The gateway spawns LAST —
/// its apply resolves the driver — and publishes both its slots.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "one private flag selecting the gateway tail of the profile"
)]
fn profile(gateway: bool) -> TrustedProfile {
    let mut selections = vec![
        ("prax/session-persistence", "persistence"),
        ("prax/session-store", "session"),
        ("prax/system-prompt", "system-prompt"),
        ("prax/tool-registry", "tools"),
        ("prax/tool-executor", "tool-executor"),
        ("prax/approval", "approval"),
        ("prax/checkpoint-policy", "checkpoint-policy"),
        ("prax/permission-policy", "permission-policy"),
        ("prax/agent-registry", "agent-registry"),
        ("prax/terminal", "terminal"),
        ("prax/terminal-executor", "terminal"),
        ("prax/llm", "llm"),
        ("prax/model-client", "llm"),
        ("prax/agent-driver-factory", "agent-loop"),
        ("prax/sandbox", "sandbox"),
        ("prax/mcp-manager", "mcp-manager"),
    ];
    let mut required: Vec<&str> = selections.iter().map(|(s, _)| *s).collect();
    if gateway {
        selections.push(("prax/frontend-gateway", "gateway"));
        selections.push(("prax/approval-decider", "gateway"));
        required.push("prax/frontend-gateway");
        required.push("prax/approval-decider");
    }
    TrustedProfile {
        required,
        selections: selections
            .into_iter()
            .map(|(service, plugin)| ProviderSelection::new(service, plugin))
            .collect(),
    }
}

/// The serve posture: reads and delegation allowed, `builtin/run` asks
/// the human behind the gateway, everything else denied.
fn serve_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/write", Effect::Allow),
            Rule::exact("builtin/edit", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Allow),
            Rule::exact("builtin/run", Effect::Ask),
        ],
        Effect::Deny,
    )
}

/// The headless posture: everything the stack ships is allowed — used
/// by `--turn`, the TUI, and the scenario harness (no human present).
fn permissive_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/*", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Allow),
        ],
        Effect::Deny,
    )
}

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

/// Load `prax.toml` from the cwd (None when absent or unparseable —
/// every consumer falls back to defaults).
fn load_toml() -> Option<toml::Table> {
    let text = std::fs::read_to_string("prax.toml").ok()?;
    toml::from_str(&text).ok()
}

/// The whole file-backed config: `[llm]`, `[server]`, `[workspace]`,
/// `[selector]` — every field with a default, env where noted.
#[derive(Debug, Clone)]
pub struct FileConfig {
    /// Gateway port (env `PRAX_PORT` wins).
    pub port: u16,
    /// Gateway bearer token; published as `PRAX_GATEWAY_TOKEN` for the
    /// gateway crate at boot (None = auth off, loopback-only).
    pub token: Option<String>,
    /// Workspace root (env `PRAX_WORKSPACE` wins).
    pub workspace: PathBuf,
    /// Data dir (env `PRAX_DATA_DIR` wins).
    pub data_dir: PathBuf,
    /// Mount the heuristic step selector.
    pub selector: bool,
}

/// Read `prax.toml` + env overrides into a [`FileConfig`].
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
    let selector = section("selector")
        .and_then(|s| s.get("engine"))
        .and_then(|v| v.as_str())
        .is_some_and(|engine| engine == "heuristic");
    FileConfig {
        port,
        token,
        workspace,
        data_dir,
        selector,
    }
}

/// The LLM-backed compaction summarizer: flattens the model-visible
/// transcript (bounded), asks the same route the loop uses, and
/// degrades to a deterministic note when the model cannot be reached.
struct LlmSummarizer {
    /// The live rendezvous; the model seam resolves at summarize time.
    ctx: Context,
    /// The route summaries ride.
    route: prax_contract::llm::ModelRoute,
}

impl Summarizer for LlmSummarizer {
    fn summarize(&self, events: &[prax_contract::session::SessionEvent]) -> String {
        use prax_contract::llm::{ContentBlock, RequestMessage};
        use prax_contract::session::SessionEventData;

        let mut transcript = String::new();
        for event in events {
            match &event.data {
                SessionEventData::UserMessage {
                    message: RequestMessage::User { content },
                    ..
                } => {
                    for block in content {
                        if let ContentBlock::Text { text } = block {
                            transcript.push_str("USER: ");
                            transcript.push_str(text);
                            transcript.push('\n');
                        }
                    }
                }
                SessionEventData::AssistantMessage { content, .. } => {
                    for block in content {
                        if let ContentBlock::Text { text } = block {
                            transcript.push_str("ASSISTANT: ");
                            transcript.push_str(text);
                            transcript.push('\n');
                        }
                    }
                }
                _ => {}
            }
        }
        let bound = 12_000;
        if transcript.len() > bound {
            transcript.drain(..transcript.len() - bound);
        }

        let request = prax_contract::llm::LlmRequest {
            model_route: self.route.clone(),
            messages: vec![
                RequestMessage::System {
                    text: "Summarize the conversation so far for future context. Keep key \
                           facts, decisions, file paths, and any codes or numbers verbatim."
                        .to_owned(),
                },
                RequestMessage::User {
                    content: vec![ContentBlock::Text { text: transcript }],
                },
            ],
            tool_schemas: Vec::new(),
            generation: prax_contract::tool::Generation(0),
            timeout: prax_contract::llm::DEFAULT_TIMEOUT,
            request_id: prax_contract::llm::ProviderRequestId(format!(
                "compaction-{}",
                uuid::Uuid::new_v4()
            )),
        };
        // Summarizer is a sync trait; the model call rides a throwaway
        // runtime under block_in_place (the hook runs on the gateway's
        // multi-thread runtime). An unresolvable model seam degrades
        // exactly like an unreachable model: the deterministic note.
        let summary = tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let service = self.ctx.try_service::<ModelClientService>().ok()?;
            runtime.block_on(async {
                let Ok(attempt) = service.model.complete(&request).await else {
                    return None;
                };
                let mut summary = String::new();
                for block in &attempt.content {
                    if let ContentBlock::Text { text } = block {
                        summary.push_str(text);
                    }
                }
                Some(summary)
            })
        });
        match summary {
            Some(text) if !text.trim().is_empty() => text,
            _ => "(compaction summary unavailable: the model could not be reached)".to_owned(),
        }
    }
}

/// Path helper for consumers building scenarios/TUIs: ensure a dir
/// exists before the stack writes into it.
///
/// # Errors
///
/// The underlying io error.
pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}
