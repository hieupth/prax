//! `prax` — the CLI: one binary, two postures.
//!
//! ```text
//! prax                      serve: full stack + gateway HTTP+SSE on 7481
//! prax --turn "..."         one headless agent turn (no gateway)
//! ```
//!
//! Serve posture: `builtin/run` asks the human behind the gateway;
//! headless: everything ships allowed. Config from `prax.toml` + env
//! (`PRAX_LLM_*`, `PRAX_PORT`, `PRAX_GATEWAY_TOKEN`, `PRAX_WORKSPACE`,
//! `PRAX_DATA_DIR`, `PRAX_MODE`); the model key is read at request
//! time from the route's env var (`GLM_API_KEY` by default).

// A CLI's own stdout/stderr is its face; printing is the point.
#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use std::time::Duration;

use prax::contract::auth::PrincipalId;
use prax::contract::session::AgentRegistrySlot;
use prax::contract::turn::TurnDriverSlot;
use prax::{BootStackBuilder, PolicyConfig, StackConfig, load_config};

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
    let code = match prax_run(turn) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prax: {error}");
            1
        }
    };
    std::process::exit(code);
}

#[tokio::main(flavor = "multi_thread")]
async fn prax_run(turn: Option<String>) -> Result<(), String> {
    let file = load_config();
    let token_configured = file.token.is_some();
    let stack_config = StackConfig {
        gateway: turn.is_none(),
        permissive: turn.is_some(),
        selector: file.selector,
        workspace: file.workspace.clone(),
        data_dir: file.data_dir.clone(),
        port: file.port,
        token: file.token,
    };
    // The operator's policy knobs flow from the config load into the
    // boot: the initial permission mode, the `[policy]` rule rows, and
    // the command-prefix allowlist (the load has warned about and
    // skipped every invalid entry already), plus the `[mcp.servers]`
    // stdio servers the boot spawns and registers.
    let stack = BootStackBuilder::new(stack_config)
        .with_policy_config(PolicyConfig {
            initial_mode: file.mode.clone(),
            file_rules: file.policy_rules.clone(),
            command_prefixes: file.command_prefixes.clone(),
        })
        .with_mcp_servers(file.mcp_servers)
        .build()
        .await?;

    if let Some(text) = turn {
        println!(
            "boot ok: {} plugins, headless turn",
            stack.host.roster().len()
        );
        run_turn(&stack.ctx, &text).await?;
        stack
            .host
            .shutdown()
            .await
            .map_err(|error| format!("shutdown failed: {error:?}"))?;
        println!("teardown ok");
        return Ok(());
    }
    let addr = stack.addr.expect("serve mode binds a listener");
    let listener = stack.listener.expect("serve mode has a listener");
    let app = stack.app.expect("serve mode assembles a router");
    println!(
        "boot ok: {} plugins; gateway on http://{addr} (token auth: {})",
        stack.host.roster().len(),
        if token_configured { "on" } else { "off" }
    );
    println!("Ctrl-C to stop");
    axum::serve(listener, app)
        .await
        .map_err(|error| format!("gateway stopped: {error}"))?;
    stack
        .host
        .shutdown()
        .await
        .map_err(|error| format!("shutdown failed: {error:?}"))?;
    println!("teardown ok");
    Ok(())
}

/// One agent, one session, one user message, driven to settlement.
async fn run_turn(ctx: &cordis_core::Context, text: &str) -> Result<(), String> {
    let agents = ctx
        .try_service::<AgentRegistrySlot>()
        .map_err(|error| format!("agent registry unavailable: {error}"))?;
    let driver = ctx
        .try_service::<TurnDriverSlot>()
        .map_err(|error| format!("driver unavailable: {error}"))?;
    let now = prax_sessions::core::now_millis();
    let agent = agents
        .registry
        .create(PrincipalId("operator".to_owned()), now)
        .map_err(|error| format!("agent creation failed: {error:?}"))?;
    println!("agent {} — turn starts", agent.id.0);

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
