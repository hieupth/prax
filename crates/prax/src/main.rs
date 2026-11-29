//! `prax` — the CLI: one binary, three surfaces.
//!
//! ```text
//! prax                      serve: full stack + gateway HTTP+SSE on 7481
//! prax --tui                the TUI over the gateway: full stack, gateway on
//!                           an ephemeral loopback port, bearer-gated
//! prax --tui --continue     the same, reopening the most recent session
//! prax --tui --resume ID    the same, reopening exactly that session
//! prax --turn "..."         one headless agent turn (no gateway)
//! prax --turn "..." --output-format json
//!                           the same turn as one JSON report object on stdout
//! prax -p "..."             one-shot turn; stdout carries only the result
//! prax -p "..." --output-format json
//!                           the same, as one JSON object over the report
//! prax --headless           the stack with no UI: the gateway only — what
//!                           bare `prax` does, made explicit
//! ```
//!
//! Serve and `--tui` posture: `builtin/run` asks the human behind the
//! gateway; headless: everything ships allowed. Config from `prax.toml`
//! and env (`PRAX_LLM_*`, `PRAX_PORT`, `PRAX_GATEWAY_TOKEN`,
//! `PRAX_WORKSPACE`, `PRAX_DATA_DIR`, `PRAX_MODE`); the model key is
//! read at request time from the route's env var (`GLM_API_KEY` by
//! default).

// A CLI's own stdout/stderr is its face; printing is the point.
#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

mod print;

use std::time::Duration;

use prax::{
    BootStackBuilder, FileConfig, PolicyConfig, SandboxConfig, StackConfig, TrustSeam, load_config,
    trust_store_path, workspace_trusted,
};

/// How long one `--turn`/`--print` may take before we give up on it.
pub(crate) const TURN_TIMEOUT: Duration = Duration::from_secs(300);

/// What the caller asked the CLI to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Serve posture (no prompt given).
    Serve,
    /// The TUI surface (`--tui`): the full stack with the gateway on an
    /// ephemeral loopback port, the TUI event loop attached over
    /// HTTP + SSE.
    Tui,
    /// The explicit no-UI name of the serve surface (`--headless`):
    /// what bare `prax` runs, spelled out — the gateway stays on the
    /// configured port with the ask posture, and no TUI attaches.
    Headless,
    /// One headless turn, human-facing narration (`--turn`).
    Turn,
    /// One headless turn, stdout carries only the result
    /// (`-p`/`--print`).
    Print,
}

/// One parsed invocation: the posture, its prompt (one-shot modes
/// only), the report format, and where the TUI conversation starts.
struct Invocation {
    mode: Mode,
    prompt: Option<String>,
    format: print::OutputFormat,
    resume: prax_tui::Resume,
}

/// The usage text; documents the surface flags, the TUI's resume
/// flags, and both one-shot flags.
const USAGE: &str = "usage: prax [--tui [--continue | --resume ID] | --headless] \
[--turn \"message\" | -p \"message\"] [--output-format text|json]\n\
                     prax                          serve: full stack + gateway HTTP+SSE\n\
  --tui                the TUI over the gateway: full stack, gateway on an\n\
                       ephemeral loopback port (bearer-gated)\n\
                       ephemeral loopback port (bearer-gated)\n\
  --continue           with --tui: reopen the most recently modified session\n\
  --resume ID          with --tui: reopen exactly that session\n\
  --headless           the stack with no UI: the gateway only — what bare\n\
                       `prax` does, made explicit\n\
  --turn TEXT          one headless agent turn (no gateway)\n\
  -p, --print TEXT     one-shot turn; stdout carries only the result\n\
  --output-format FMT  text (default) or json — one JSON object over the\n\
                       settled report: {final_text, steps, turn, usage}";

fn main() {
    let invocation = match parse_args(std::env::args().skip(1)) {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let code = match prax_run(invocation) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prax: {error}");
            1
        }
    };
    std::process::exit(code);
}

/// Parse the CLI flags. The surface flags (`--tui`, `--headless`) and
/// both one-shot flags are mutually exclusive, in either argument
/// order; `--output-format` applies to the one-shot modes; the TUI's
/// resume flags (`--continue`, `--resume ID`) are valid ONLY together
/// with `--tui`, at most one of them.
///
/// # Errors
///
/// Unknown flags, missing values, a value for `--output-format` that
/// [`print::OutputFormat::parse`] refuses, two surface/one-shot flags
/// given together, a resume flag without `--tui`, both resume flags,
/// or a `--resume` value that is not a session id (a uuid) — the
/// usage text rides along for the caller to print.
fn parse_args(args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    const ONE_SURFACE: &str = "only one of --tui / --headless / --turn / --print may be given";
    const ONE_RESUME: &str = "only one of --continue / --resume may be given";
    let mut mode = Mode::Serve;
    let mut prompt: Option<String> = None;
    let mut format = print::OutputFormat::default();
    let mut resume: Option<prax_tui::Resume> = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tui" | "--headless" => {
                if mode != Mode::Serve {
                    return Err(ONE_SURFACE.to_owned());
                }
                mode = if arg == "--tui" {
                    Mode::Tui
                } else {
                    Mode::Headless
                };
            }
            "--continue" => {
                if resume.is_some() {
                    return Err(ONE_RESUME.to_owned());
                }
                resume = Some(prax_tui::Resume::Continue);
            }
            "--resume" => {
                if resume.is_some() {
                    return Err(ONE_RESUME.to_owned());
                }
                let Some(id) = args.next() else {
                    return Err("--resume needs a session id (a uuid)".to_owned());
                };
                let parsed = id
                    .parse::<uuid::Uuid>()
                    .map_err(|error| format!("--resume needs a session id (a uuid): {error}"))?;
                resume = Some(prax_tui::Resume::Session(
                    prax::contract::session::SessionId(parsed),
                ));
            }
            "--turn" | "-p" | "--print" => {
                if mode != Mode::Serve || prompt.is_some() {
                    return Err(ONE_SURFACE.to_owned());
                }
                let Some(text) = args.next() else {
                    return Err(format!("{arg} needs a prompt argument"));
                };
                mode = if arg == "--turn" {
                    Mode::Turn
                } else {
                    Mode::Print
                };
                prompt = Some(text);
            }
            "--output-format" => {
                let Some(value) = args.next() else {
                    return Err("--output-format needs a value (text|json)".to_owned());
                };
                format = print::OutputFormat::parse(&value)?;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    // The resume flags are the TUI's alone: anywhere else they are a
    // usage error, like the other misuse.
    if resume.is_some() && mode != Mode::Tui {
        return Err("--continue / --resume are only valid together with --tui".to_owned());
    }
    Ok(Invocation {
        mode,
        prompt,
        format,
        resume: resume.unwrap_or(prax_tui::Resume::Fresh),
    })
}

/// The boot inputs for one invocation: the one-shot modes (`--turn`,
/// `-p`) are the headless boots — no listener, permissive — while every
/// surface mode (`prax` bare, `--headless`, `--tui`) pairs the gateway
/// with the ask policy (the gateway+permissive pairing is refused at
/// boot). The serve surfaces keep the operator's configured port and
/// token; `--tui` alone binds an EPHEMERAL loopback port (the TUI
/// learns the chosen port from the boot in-process) and mints a token
/// when the operator configured none — its listener is never open, and
/// the value never reaches stdout, argv, or the environment.
fn boot_inputs(invocation: &Invocation, file: &FileConfig) -> StackConfig {
    let serve_posture = !matches!(invocation.mode, Mode::Turn | Mode::Print);
    StackConfig {
        gateway: serve_posture,
        permissive: !serve_posture,
        workspace: file.workspace.clone(),
        data_dir: file.data_dir.clone(),
        port: if invocation.mode == Mode::Tui {
            0
        } else {
            file.port
        },
        token: if invocation.mode == Mode::Tui {
            Some(file.token.clone().unwrap_or_else(generate_gateway_token))
        } else {
            file.token.clone()
        },
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn prax_run(invocation: Invocation) -> Result<(), String> {
    let file = load_config()?;
    let token_configured = file.token.is_some();
    // The TRUST KEY is the launch directory — where `prax.toml` was
    // loaded from — canonicalized inside the trust read (symlinked
    // aliases resolve to the same key). It is NEVER the workspace root
    // the file names: a value read out of the very file being gated
    // must not choose the trust decision (fx1).
    let launch_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let stack_config = boot_inputs(&invocation, &file);
    // The `--tui` bearer token: the caller owns what it passed in, so
    // it is cloned out of the config before the builder consumes it and
    // handed to the TUI hook — the exact credential the gateway
    // demands.
    let tui_token = stack_config.token.clone();
    // The operator's policy knobs flow from the config load into the
    // boot: the initial permission mode, the `[policy]` rule rows, and
    // the command-prefix allowlist (the load refuses an unknown mode or
    // an invalid rule row — the security posture never degrades), plus
    // the `[mcp.servers]` stdio servers the boot spawns and registers,
    // the `[hooks]` templates around every dispatch, and the
    // `[sandbox]` confinement mode. An untrusted LAUNCH directory
    // (absent from the operator-level trust store, `PRAX_TRUST` not
    // `1`) withholds all of the file-derived knobs and boots restricted.
    // The trust seam rides along so the gateway's `POST /v1/trust`
    // persists into the operator-level store through the same flow the
    // TUI uses.
    let stack = BootStackBuilder::new(stack_config)
        .with_policy_config(PolicyConfig {
            initial_mode: file.mode.clone(),
            file_rules: file.policy_rules.clone(),
            command_prefixes: file.command_prefixes.clone(),
            trusted: workspace_trusted(&launch_dir),
        })
        .with_trust_seam(TrustSeam {
            store: trust_store_path(None),
            launch_dir: launch_dir.clone(),
        })
        .with_mcp_servers(file.mcp_servers)
        .with_hooks(file.hooks)
        .with_sandbox_config(SandboxConfig {
            mode: file.sandbox_mode.clone(),
            share_net: file.sandbox_share_net,
            ..SandboxConfig::default()
        })
        .build()
        .await?;

    // stdout carries only the result whenever a machine reads it —
    // `--print`, or `--output-format json`; the boot/teardown
    // narration moves to stderr there. Plain `--turn` keeps its
    // human-facing stdout narration.
    let quiet = invocation.mode == Mode::Print || invocation.format == print::OutputFormat::Json;
    let note = |message: &str| {
        if quiet {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    };

    match invocation.mode {
        // The serve surface — bare `prax`, or `--headless` spelling the
        // same thing explicitly: the gateway on the configured port,
        // the ask posture, the operator watching; no TUI attaches.
        Mode::Serve | Mode::Headless => {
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
        }
        Mode::Tui => run_tui_stack(stack, tui_token, invocation.resume).await?,
        Mode::Turn | Mode::Print => {
            let prompt = invocation.prompt.expect("one-shot modes carry a prompt");
            note(&format!(
                "boot ok: {} plugins, headless turn",
                stack.host.roster().len()
            ));
            match run_one_shot(&stack.ctx, &prompt, invocation.mode, invocation.format).await? {
                OneShotOutput::Printed => {}
                OneShotOutput::Report(rendered) => println!("{rendered}"),
            }
            stack
                .host
                .shutdown()
                .await
                .map_err(|error| format!("shutdown failed: {error:?}"))?;
            note("teardown ok");
        }
    }
    Ok(())
}

/// A fresh loopback bearer token for `--tui` when the operator
/// configured none: 128 bits of uuid randomness, hex-encoded. The value
/// stays in-process — handed to the gateway as boot data and to the TUI
/// hook, never printed, never passed through argv or the environment.
fn generate_gateway_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The single door the TUI event loop runs through: the gateway-
/// speaking client from the prax-tui crate. The boot has already done
/// everything a gateway client needs — the gateway answers on
/// `http://127.0.0.1:{port}` and `token` is the bearer credential it
/// demands (minted by this binary when the operator configured none) —
/// so the hook is one call into the TUI lib's blocking entry, with
/// `resume` carrying the `--continue` / `--resume <id>` start. This
/// binary gains no other UI path.
fn run_tui_against_gateway(port: u16, token: &str, resume: prax_tui::Resume) -> Result<(), String> {
    prax_tui::run_against(port, Some(token.to_owned()), resume)
}

/// The `--tui` surface over a booted stack: the gateway (already bound
/// to its ephemeral loopback port by the boot) serves for as long as
/// the TUI event loop runs — the TUI reaches the agent ONLY over this
/// HTTP+SSE face — and the loop itself runs through the one hook, off
/// the async workers (a blocking terminal app). The terminal is the
/// TUI's: nothing is printed to stdout or stderr while it runs. When
/// the loop returns — quit key, error, gateway death — the server
/// stops and the stack tears down; nothing is left half-running on an
/// error path.
///
/// # Errors
///
/// The TUI's own failure (an unreachable gateway is impossible here —
/// the listener is in-process — but a refused attach, a failed
/// replay, or a failed draw surface as one readable line) or a failed
/// shutdown — human-readable.
async fn run_tui_stack(
    stack: prax::BootedStack,
    token: Option<String>,
    resume: prax_tui::Resume,
) -> Result<(), String> {
    let addr = stack.addr.expect("tui mode binds a listener");
    let listener = stack.listener.expect("tui mode has a listener");
    let app = stack.app.expect("tui mode assembles a router");
    // `--tui` always boots a bearer token — minted in `boot_inputs`
    // when the operator configured none.
    let token = token.expect("tui mode boots a bearer token");
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .map_err(|error| format!("gateway stopped: {error}"))
    });
    let tui =
        tokio::task::spawn_blocking(move || run_tui_against_gateway(addr.port(), &token, resume));
    let outcome = match tui.await {
        Ok(result) => result,
        Err(error) => Err(format!("the TUI task failed: {error:?}")),
    };
    server.abort();
    let _ = server.await;
    stack
        .host
        .shutdown()
        .await
        .map_err(|error| format!("shutdown failed: {error:?}"))?;
    outcome?;
    Ok(())
}

/// What one one-shot turn left for stdout.
enum OneShotOutput {
    /// The text face printed its narration and framed final on stdout
    /// as the turn ran — nothing left to print.
    Printed,
    /// The quiet face: stdout must carry exactly this rendered report
    /// (narration already went to stderr).
    Report(String),
}

/// One one-shot turn (`--turn` or `-p`), driven to settlement. The
/// format picks the face: plain-text `--turn` keeps today's stdout
/// narration, while `--print` — and `--turn --output-format json`,
/// which rides the SAME printer path (one serializer, no second
/// format; round 5: the flag is never silently ignored) — keep
/// stdout report-only, narration on stderr.
///
/// # Errors
///
/// Unavailable seams, a turn that failed or did not settle within
/// [`TURN_TIMEOUT`] — human-readable.
async fn run_one_shot(
    ctx: &cordis_core::Context,
    prompt: &str,
    mode: Mode,
    format: print::OutputFormat,
) -> Result<OneShotOutput, String> {
    if mode == Mode::Turn && format == print::OutputFormat::Text {
        // The chatty face prints its own narration and the framed
        // final text on stdout.
        run_turn(ctx, prompt).await?;
        Ok(OneShotOutput::Printed)
    } else {
        // The quiet face narrates on stderr; stdout gets the rendered
        // report and nothing else.
        Ok(OneShotOutput::Report(
            print::one_shot(ctx, prompt, format).await?,
        ))
    }
}

/// One agent, one session, one user message, driven to settlement —
/// the human-facing `--turn` face (stdout narration included).
async fn run_turn(ctx: &cordis_core::Context, text: &str) -> Result<(), String> {
    let agents = ctx
        .try_service::<prax::contract::session::AgentRegistrySlot>()
        .map_err(|error| format!("agent registry unavailable: {error}"))?;
    let driver = ctx
        .try_service::<prax::contract::turn::TurnDriverSlot>()
        .map_err(|error| format!("driver unavailable: {error}"))?;
    let now = prax_sessions::core::now_millis();
    let agent = agents
        .registry
        .create(
            prax::contract::auth::PrincipalId("operator".to_owned()),
            now,
        )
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use prax::contract::llm::{
        AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
        TokenUsage,
    };

    use super::{FileConfig, Mode, OneShotOutput, USAGE, boot_inputs, parse_args, run_one_shot};

    fn args(values: &[&str]) -> impl Iterator<Item = String> {
        values.iter().map(|value| (*value).to_owned())
    }

    #[test]
    fn no_args_is_serve() {
        let invocation = parse_args(args(&[])).expect("parses");
        assert_eq!(invocation.mode, Mode::Serve);
        assert!(invocation.prompt.is_none());
    }

    #[test]
    fn turn_print_and_the_output_format_parse() {
        let invocation = parse_args(args(&["--turn", "hello"])).expect("parses");
        assert_eq!(invocation.mode, Mode::Turn);
        assert_eq!(invocation.prompt.as_deref(), Some("hello"));

        for flag in ["-p", "--print"] {
            let invocation = parse_args(args(&[flag, "hello"])).expect("parses");
            assert_eq!(invocation.mode, Mode::Print);
            assert_eq!(invocation.prompt.as_deref(), Some("hello"));
        }

        // The format flag may sit before or after the prompt.
        let invocation =
            parse_args(args(&["-p", "hi", "--output-format", "json"])).expect("parses");
        assert_eq!(invocation.format, crate::print::OutputFormat::Json);
        let invocation =
            parse_args(args(&["--output-format", "json", "-p", "hi"])).expect("parses");
        assert_eq!(invocation.format, crate::print::OutputFormat::Json);
    }

    #[test]
    fn broken_invocations_are_refused() {
        assert!(parse_args(args(&["--turn"])).is_err(), "missing prompt");
        assert!(parse_args(args(&["-p"])).is_err(), "missing prompt");
        assert!(
            parse_args(args(&["--output-format"])).is_err(),
            "missing value"
        );
        assert!(
            parse_args(args(&["--output-format", "yaml", "-p", "hi"])).is_err(),
            "unknown format refused"
        );
        assert!(parse_args(args(&["--wat"])).is_err(), "unknown flag");
        assert!(
            parse_args(args(&["--turn", "a", "-p", "b"])).is_err(),
            "two prompts refused"
        );
    }

    /// The usage text names the surface flags and both one-shot flags —
    /// the operator-facing contract of this task.
    #[test]
    fn usage_documents_both_flags() {
        assert!(USAGE.contains("--print"), "usage names --print: {USAGE}");
        assert!(
            USAGE.contains("--output-format"),
            "usage names --output-format: {USAGE}"
        );
        assert!(USAGE.contains("--turn"), "usage keeps --turn: {USAGE}");
        assert!(USAGE.contains("--tui"), "usage names --tui: {USAGE}");
        assert!(
            USAGE.contains("--headless"),
            "usage names --headless: {USAGE}"
        );
    }

    /// RED (p2a): the surface flags did not parse. `--tui` parses into
    /// the TUI mode, `--headless` into the explicit headless one, and
    /// the surface/one-shot flags stay mutually exclusive in either
    /// argument order; bare `prax` still means serve.
    #[test]
    fn tui_and_headless_parse_and_stay_exclusive() {
        let invocation = parse_args(args(&["--tui"])).expect("--tui parses");
        assert_eq!(invocation.mode, Mode::Tui);
        assert!(invocation.prompt.is_none());

        let invocation = parse_args(args(&["--headless"])).expect("--headless parses");
        assert_eq!(invocation.mode, Mode::Headless);
        assert!(invocation.prompt.is_none());

        for pair in [
            &["--tui", "--turn", "x"][..],
            &["--turn", "x", "--tui"][..],
            &["--tui", "-p", "x"][..],
            &["--headless", "--turn", "x"][..],
            &["--turn", "x", "--headless"][..],
            &["--headless", "--tui"][..],
            &["--tui", "--headless"][..],
        ] {
            assert!(
                parse_args(args(pair)).is_err(),
                "the surface and one-shot flags are mutually exclusive: {pair:?}"
            );
        }

        // Bare prax still means serve — the default is pinned.
        assert_eq!(parse_args(args(&[])).expect("parses").mode, Mode::Serve);
    }

    /// RED (p2a, corrected): `--headless` first refused as "no job" —
    /// but the owner's rule is that it RUNS: it is the explicit name of
    /// the no-UI surface, so its boot inputs must be exactly bare
    /// `prax`'s — the gateway on the configured port, the configured
    /// token, the ask posture. One function builds both, and the pin
    /// compares the four posture-bearing fields.
    #[test]
    fn headless_boot_inputs_equal_serves() {
        let file = FileConfig {
            port: 7481,
            token: Some("cfg-token".to_owned()),
            workspace: PathBuf::from("/ws"),
            data_dir: PathBuf::from("/data"),
            mode: None,
            policy_rules: Vec::new(),
            command_prefixes: Vec::new(),
            mcp_servers: Vec::new(),
            sandbox_mode: "unconfined".to_owned(),
            sandbox_share_net: false,
            hooks: prax_tools::Hooks::default(),
        };
        let parsed = |flags: &[&str]| parse_args(args(flags)).expect("the invocation parses");
        let serve = boot_inputs(&parsed(&[]), &file);
        let headless = boot_inputs(&parsed(&["--headless"]), &file);
        assert_eq!(
            serve.gateway, headless.gateway,
            "`--headless` boots the same gateway flag as bare `prax`"
        );
        assert_eq!(
            serve.permissive, headless.permissive,
            "`--headless` boots the same posture as bare `prax`"
        );
        assert_eq!(
            serve.port, headless.port,
            "`--headless` keeps the configured port, like bare `prax`"
        );
        assert_eq!(
            serve.token, headless.token,
            "`--headless` keeps the configured token, like bare `prax`"
        );
    }

    /// The TUI resume flags parse only together with `--tui`: both
    /// forms land in the invocation, a bare uuid is demanded, one
    /// resume flag at a time is allowed, and anywhere else (`--turn`,
    /// bare `prax`) they are a usage error. Red on part 2a's parser:
    /// the flags did not exist (unknown-argument refusals).
    #[test]
    fn the_tui_resume_flags_parse_only_with_tui() {
        use prax::contract::session::SessionId;
        let fresh = parse_args(args(&["--tui"])).expect("parses");
        assert!(
            matches!(fresh.resume, prax_tui::Resume::Fresh),
            "`--tui` alone starts a fresh conversation"
        );

        let continued = parse_args(args(&["--tui", "--continue"])).expect("parses");
        assert_eq!(continued.mode, Mode::Tui);
        assert!(
            matches!(continued.resume, prax_tui::Resume::Continue),
            "`--tui --continue` resolves to the most recent session"
        );

        let id = uuid::Uuid::new_v4();
        let resumed = parse_args(args(&["--resume", &id.to_string(), "--tui"])).expect("parses");
        assert!(
            matches!(resumed.resume, prax_tui::Resume::Session(sid) if sid == SessionId(id)),
            "`--resume ID` names that session, in either argument order"
        );

        let double = parse_args(args(&["--tui", "--continue", "--resume", &id.to_string()]))
            .err()
            .expect("both resume flags are refused");
        assert!(
            double.contains("only one"),
            "the refusal names the rule: {double}"
        );

        let bad_id = parse_args(args(&["--tui", "--resume", "not-a-uuid"]))
            .err()
            .expect("a non-uuid resume is refused");
        assert!(
            bad_id.contains("uuid"),
            "the refusal names the uuid demand: {bad_id}"
        );

        let missing_id = parse_args(args(&["--tui", "--resume"]))
            .err()
            .expect("a resume without a value is refused");
        assert!(
            missing_id.contains("--resume"),
            "the refusal names the flag"
        );

        for orphan in [
            vec!["--continue"],
            vec!["--resume", &id.to_string()],
            vec!["--turn", "hi", "--continue"],
            vec!["--headless", "--resume", &id.to_string()],
        ] {
            let error = parse_args(args(&orphan))
                .err()
                .expect("a resume flag without --tui is refused");
            assert!(
                error.contains("--tui"),
                "the refusal names the --tui pairing: {error} for {orphan:?}"
            );
        }
    }

    // ---------- the one-shot faces (round 5) ----------

    /// A scripted model: every attempt answers the same text and
    /// reports the same usage — enough seam for a one-shot turn.
    struct ScriptedReply(&'static str);

    impl ModelClient for ScriptedReply {
        fn complete<'a>(
            &'a self,
            _request: &'a LlmRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
        > {
            Box::pin(async move {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::Text {
                        text: self.0.to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: Some(TokenUsage {
                        input: 10,
                        output: 5,
                        ..TokenUsage::default()
                    }),
                    chunks: Vec::new(),
                })
            })
        }
    }

    /// A headless scripted stack — the print.rs rig's shape — so the
    /// one-shot face tests drive the real boot with no network.
    async fn scripted_stack(tag: &str) -> prax::BootedStack {
        let dir = std::env::temp_dir().join(format!("prax-main-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir the boot dir");
        let workspace: PathBuf = dir.clone();
        prax::BootStackBuilder::new(prax::StackConfig {
            gateway: false,
            permissive: true,
            workspace,
            data_dir: dir.join("data"),
            port: 0,
            token: None,
        })
        .model_client(Arc::new(ScriptedReply("scripted reply")))
        .build()
        .await
        .expect("scripted boot")
    }

    /// RED (round 5): `--turn "…" --output-format json` accepted the
    /// flag and then IGNORED it — the turn path printed human narration
    /// on stdout and never emitted JSON. The Turn+Json invocation must
    /// ride the SAME quiet printer path as `-p` (one serializer, no
    /// second format): the stdout payload is the parseable report
    /// document, and the human narration stays on stderr.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_with_json_output_rides_the_quiet_printer_path() {
        let stack = scripted_stack("turn-json").await;
        let outcome = run_one_shot(
            &stack.ctx,
            "ping",
            Mode::Turn,
            crate::print::OutputFormat::Json,
        )
        .await
        .expect("the turn settles");
        let OneShotOutput::Report(rendered) = outcome else {
            panic!(
                "--turn --output-format json must render through the quiet \
                 printer path, not the narrated text face"
            );
        };
        let parsed: serde_json::Value = serde_json::from_str(&rendered)
            .unwrap_or_else(|error| panic!("stdout must parse as JSON ({error}): {rendered}"));
        assert_eq!(
            parsed["final_text"], "scripted reply",
            "the final text is the model's answer: {rendered}"
        );
        assert_eq!(parsed["steps"], 1, "one scripted step: {rendered}");
        assert_eq!(parsed["turn"], 1, "the first turn: {rendered}");
        assert_eq!(
            parsed["usage"]["input"], 10,
            "the provider usage travels: {rendered}"
        );
        assert_eq!(
            parsed["usage"]["output"], 5,
            "completion tokens travel: {rendered}"
        );
        stack.host.shutdown().await.expect("clean teardown");
    }

    /// Text `--turn` keeps today's behavior: the printed face — its
    /// narration and framed final go to stdout as the turn runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_with_text_output_keeps_the_printed_face() {
        let stack = scripted_stack("turn-text").await;
        let outcome = run_one_shot(
            &stack.ctx,
            "ping",
            Mode::Turn,
            crate::print::OutputFormat::Text,
        )
        .await
        .expect("the turn settles");
        assert!(
            matches!(outcome, OneShotOutput::Printed),
            "text --turn narrates on stdout"
        );
        stack.host.shutdown().await.expect("clean teardown");
    }
}
