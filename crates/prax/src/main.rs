//! `prax` — the minimal binary: boots the whole 9-crate plugin stack
//! through the Host and can drive one agent turn end to end.
//!
//! ```text
//! prax                      boot, prove readiness, shut down (no key needed)
//! prax --turn "..."         boot, create an agent, run one turn, shut down
//! ```
//!
//! Model route: `Routes::glm_default()` unless overridden by
//! `PRAX_LLM_BASE_URL` / `PRAX_LLM_MODEL` / `PRAX_LLM_API_KEY_ENV`; the
//! key itself is read (at request time) from the route's env var —
//! `GLM_API_KEY` by default.
//!
//! Permission posture (the explicit list IS the posture): the file tools
//! and `tool-shell/bash` are allowed; everything else is denied. No
//! gateway is booted, so no human answers `ask` verdicts — nothing is
//! placed on `ask`.

// A CLI's own stdout/stderr is its face; printing is the point.
#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use std::path::PathBuf;
use std::time::Duration;

use cordis_core::{Context, Plugin};
use prax_agent_registry::AgentRegistryPlugin;
use prax_agent_registry::registry::AgentRegistryService;
use prax_approval::ApprovalPlugin;
use prax_contract::auth::PrincipalId;
use prax_contract::llm::ModelClientService;
use prax_contract::terminal::TerminalExecutorService;
use prax_core::host::{Host, ReadinessProbe};
use prax_core::profile::{ProviderSelection, TrustedProfile};
use prax_core::resolver::PluginRegistry;
use prax_durable_react_agent_loop::ReactDriverService;
use prax_durable_react_agent_loop::ReactLoopPlugin;
use prax_durable_react_agent_loop::driver::BackoffPolicy;
use prax_llm_openai_provider::LlmPlugin;
use prax_llm_openai_provider::routes::{Flavor, RouteConfig, Routes};
use prax_permission_policy::PermissionPlugin;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::SessionCore;
use prax_sessions::{CheckpointPolicyPlugin, PersistencePlugin, SessionPlugin};
use prax_shell::bash_plugin::ToolShellPlugin;
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::TerminalPlugin;
use prax_system_prompt::SystemPromptPlugin;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::ToolExecutorPlugin;
use prax_tools::executor::ToolExecutorService;
use prax_tools::files_plugin::ToolFilesPlugin;
use prax_tools::registry::ToolRegistryService;
use prax_tools::registry_plugin::ToolsPlugin;

/// How long one `--turn` may take before we give up on it.
const TURN_TIMEOUT: Duration = Duration::from_secs(300);

fn main() {
    let mut args = std::env::args().skip(1);
    let turn = match (args.next().as_deref(), args.next()) {
        (Some("--turn"), Some(text)) => Some(text),
        (None, None) => None,
        _ => {
            eprintln!("usage: prax [--turn \"message to the agent\"]");
            std::process::exit(2);
        }
    };
    let code = match prax_boot_and_run(turn) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prax: {error}");
            1
        }
    };
    std::process::exit(code);
}

/// Boot the stack, optionally run one turn, always shut down cleanly.
#[tokio::main(flavor = "current_thread")]
async fn prax_boot_and_run(turn: Option<String>) -> Result<(), String> {
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let data_dir = PathBuf::from(
        std::env::var("PRAX_DATA_DIR").unwrap_or_else(|_| "/tmp/prax-data".to_owned()),
    );

    let mut registry = PluginRegistry::new();
    registry.register_plugin(
        "persistence",
        PersistencePlugin::new(data_dir.join("sessions")),
    );
    registry.register_plugin("session", SessionPlugin::new());
    registry.register_plugin("system-prompt", SystemPromptPlugin::default());
    registry.register_plugin("tools", ToolsPlugin);
    registry.register_plugin("approval", ApprovalPlugin);
    registry.register_plugin("checkpoint-policy", CheckpointPolicyPlugin);
    registry.register_plugin("agent-registry", AgentRegistryPlugin);
    registry.register_plugin("terminal", TerminalPlugin::new());
    registry.register_plugin(
        "permission-policy",
        PermissionPlugin::new(Policy::from_rules(
            vec![
                Rule::exact("tool-files/*", Effect::Allow),
                Rule::exact("tool-shell/bash", Effect::Allow),
            ],
            Effect::Deny,
        )),
    );
    registry.register_plugin("tool-executor", ToolExecutorPlugin::new(4));
    registry.register_plugin("llm", LlmPlugin::new(route()));
    registry.register_plugin("agent-loop", ReactLoopPlugin::new(BackoffPolicy::default()));

    let profile = TrustedProfile {
        required: REQUIRED.to_vec(),
        selections: SELECTIONS
            .iter()
            .map(|(service, plugin)| ProviderSelection::new(service, plugin))
            .collect(),
    };

    let ctx = Context::new();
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
            ReadinessProbe::published::<CheckpointPolicyService>("prax/checkpoint-policy"),
            ReadinessProbe::published::<prax_permission_policy::PermissionPolicyService>(
                "prax/permission-policy",
            ),
            ReadinessProbe::published::<prax_approval::approval::ApprovalService>("prax/approval"),
            ReadinessProbe::published::<AgentRegistryService>("prax/agent-registry"),
            ReadinessProbe::published::<TerminalService>("prax/terminal"),
            ReadinessProbe::published::<TerminalExecutorService>("prax/terminal-executor"),
            ReadinessProbe::published::<ModelClientService>("prax/model-client"),
            ReadinessProbe::published::<ReactDriverService>("prax/agent-driver-factory"),
        ],
    )
    .await
    .map_err(|error| format!("boot failed: {error:?}"))?;
    println!(
        "boot ok: {} plugins [{}]",
        host.roster().len(),
        host.roster()
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    // The two tool providers publish no service of their own (they only
    // register INTO the tool registry), so they cannot ride the profile
    // plan — applied directly, exactly like the upstream binary. The
    // registry is already live at this point.
    let files = ToolFilesPlugin::new(&workspace);
    let files_input = files.prepare(()).expect("file tools prepare is infallible");
    files
        .apply(ctx.clone(), &files_input)
        .await
        .map_err(|error| format!("file tools failed: {error:?}"))?;
    let shell = ToolShellPlugin::deferred();
    let shell_input = shell.prepare(()).expect("tool-shell prepare is infallible");
    shell
        .apply(ctx.clone(), &shell_input)
        .await
        .map_err(|error| format!("tool-shell failed: {error:?}"))?;

    let result = match turn {
        None => Ok(()),
        Some(text) => run_turn(&ctx, &text).await,
    };

    host.shutdown()
        .await
        .map_err(|error| format!("shutdown failed: {error:?}"))?;
    println!("teardown ok");
    result
}

/// One agent, one session, one user message, driven to settlement.
async fn run_turn(ctx: &Context, text: &str) -> Result<(), String> {
    let agents = ctx
        .try_service::<AgentRegistryService>()
        .map_err(|error| format!("agent registry unavailable: {error}"))?;
    let driver = ctx
        .try_service::<ReactDriverService>()
        .map_err(|error| format!("driver unavailable: {error}"))?;
    let now = prax_sessions::core::now_millis();
    let agent = agents
        .create(PrincipalId("operator".to_owned()), now)
        .map_err(|error| format!("agent creation failed: {error:?}"))?;
    println!(
        "agent {} — session {} — turn starts",
        agent.id.0, agent.session.0
    );

    let report = tokio::time::timeout(
        TURN_TIMEOUT,
        driver.driver.run_turn(agent.id, &agent.session, text),
    )
    .await
    .map_err(|_| format!("turn did not settle within {TURN_TIMEOUT:?}"))?
    .map_err(|error| format!("turn failed: {error:?}"))?;
    println!(
        "turn {} settled: {} step(s), hit_step_limit={}",
        report.turn.0, report.steps, report.hit_step_limit
    );
    println!("--- final ---\n{}", report.final_text);
    Ok(())
}

/// The model route, overridable by env; `Routes::glm_default()` unless.
fn route() -> Routes {
    let base = std::env::var("PRAX_LLM_BASE_URL").ok();
    let model = std::env::var("PRAX_LLM_MODEL").ok();
    let key_env = std::env::var("PRAX_LLM_API_KEY_ENV").ok();
    if base.is_none() && model.is_none() && key_env.is_none() {
        return Routes::glm_default();
    }
    // Same defaults as `Routes::glm_default()`, spelled out so the
    // overrides compose.
    Routes::new(vec![RouteConfig {
        name: model.clone().unwrap_or_else(|| "glm".to_owned()),
        base_url: base.unwrap_or_else(|| "https://api.z.ai/api/paas/v4".to_owned()),
        api_key_env: key_env.unwrap_or_else(|| "GLM_API_KEY".to_owned()),
        model: model.unwrap_or_else(|| "glm-4.7".to_owned()),
        flavor: Flavor::OpenAi,
    }])
}

/// (service, plugin) pairs in spawn order; `required` mirrors them.
const SELECTIONS: &[(&str, &str)] = &[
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
];

const REQUIRED: &[&str] = &[
    "prax/session-persistence",
    "prax/session-store",
    "prax/system-prompt",
    "prax/tool-registry",
    "prax/tool-executor",
    "prax/approval",
    "prax/checkpoint-policy",
    "prax/permission-policy",
    "prax/agent-registry",
    "prax/terminal",
    "prax/terminal-executor",
    "prax/llm",
    "prax/model-client",
    "prax/agent-driver-factory",
];
