//! `prax` — the CLI: one binary, two postures.
//!
//! ```text
//! prax                      serve: full stack + gateway HTTP+SSE on 7481
//! prax --turn "..."         one headless agent turn (no gateway)
//! prax --turn "..." --output-format json
//!                           the same turn as one JSON report object on stdout
//! prax -p "..."             one-shot turn; stdout carries only the result
//! prax -p "..." --output-format json
//!                           the same, as one JSON object over the report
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

mod print;

use std::time::Duration;

use prax::{
    BootStackBuilder, PolicyConfig, SandboxConfig, StackConfig, load_config, workspace_trusted,
};

/// How long one `--turn`/`--print` may take before we give up on it.
pub(crate) const TURN_TIMEOUT: Duration = Duration::from_secs(300);

/// What the caller asked the CLI to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Serve posture (no prompt given).
    Serve,
    /// One headless turn, human-facing narration (`--turn`).
    Turn,
    /// One headless turn, stdout carries only the result
    /// (`-p`/`--print`).
    Print,
}

/// One parsed invocation: the posture, its prompt (one-shot modes
/// only), and the report format.
struct Invocation {
    mode: Mode,
    prompt: Option<String>,
    format: print::OutputFormat,
}

/// The usage text; documents both one-shot flags.
const USAGE: &str = "usage: prax [--turn \"message\" | -p \"message\"] [--output-format text|json]\n\
                     prax                          serve: full stack + gateway HTTP+SSE\n\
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

/// Parse the CLI flags. Both one-shot flags take exactly one prompt;
/// `--output-format` applies to the one-shot modes.
///
/// # Errors
///
/// Unknown flags, missing values, or a value for `--output-format`
/// that [`print::OutputFormat::parse`] refuses — the usage text rides
/// along for the caller to print.
fn parse_args(args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut mode = Mode::Serve;
    let mut prompt: Option<String> = None;
    let mut format = print::OutputFormat::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--turn" | "-p" | "--print" => {
                if mode != Mode::Serve || prompt.is_some() {
                    return Err("only one of --turn / --print may be given".to_owned());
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
    Ok(Invocation {
        mode,
        prompt,
        format,
    })
}

#[tokio::main(flavor = "multi_thread")]
async fn prax_run(invocation: Invocation) -> Result<(), String> {
    let headless = invocation.mode != Mode::Serve;
    let file = load_config()?;
    let token_configured = file.token.is_some();
    // The TRUST KEY is the launch directory — where `prax.toml` was
    // loaded from — canonicalized inside the trust read (symlinked
    // aliases resolve to the same key). It is NEVER the workspace root
    // the file names: a value read out of the very file being gated
    // must not choose the trust decision (fx1).
    let launch_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let stack_config = StackConfig {
        gateway: !headless,
        permissive: headless,
        selector: file.selector,
        workspace: file.workspace.clone(),
        data_dir: file.data_dir.clone(),
        port: file.port,
        token: file.token,
    };
    // The operator's policy knobs flow from the config load into the
    // boot: the initial permission mode, the `[policy]` rule rows, and
    // the command-prefix allowlist (the load refuses an unknown mode or
    // an invalid rule row — the security posture never degrades), plus
    // the `[mcp.servers]` stdio servers the boot spawns and registers,
    // the `[hooks]` templates around every dispatch, and the
    // `[sandbox]` confinement mode. An untrusted LAUNCH directory
    // (absent from the operator-level trust store, `PRAX_TRUST` not
    // `1`) withholds all of the file-derived knobs and boots restricted.
    let stack = BootStackBuilder::new(stack_config)
        .with_policy_config(PolicyConfig {
            initial_mode: file.mode.clone(),
            file_rules: file.policy_rules.clone(),
            command_prefixes: file.command_prefixes.clone(),
            trusted: workspace_trusted(&launch_dir),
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
        Mode::Serve => {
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
/// format; round 5: the flag used to be silently ignored) — keep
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

    use super::{Mode, OneShotOutput, USAGE, parse_args, run_one_shot};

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

    /// The usage text names both new flags — the operator-facing
    /// contract of this task.
    #[test]
    fn usage_documents_both_flags() {
        assert!(USAGE.contains("--print"), "usage names --print: {USAGE}");
        assert!(
            USAGE.contains("--output-format"),
            "usage names --output-format: {USAGE}"
        );
        assert!(USAGE.contains("--turn"), "usage keeps --turn: {USAGE}");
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
            selector: false,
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
