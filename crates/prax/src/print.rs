//! The headless one-shot quiet face (`-p/--print`, and `--turn
//! --output-format json`, which rides the same path): run one turn and
//! render its settled report for stdout consumers.
//!
//! The quiet rule: stdout carries ONLY the result — the bare final
//! text, or one JSON object built by a crate-local serializer over the
//! contract report (no new contract types). Progress narration goes to
//! stderr so scripts can pipe stdout untouched.

use serde::Serialize;

use prax::contract::auth::PrincipalId;
use prax::contract::session::AgentRegistrySlot;
use prax::contract::turn::{TurnDriverSlot, TurnReport};

/// How a one-shot turn's report renders on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OutputFormat {
    /// The final assistant text, bare.
    #[default]
    Text,
    /// One JSON object: `{final_text, steps, turn, usage}`.
    Json,
}

impl OutputFormat {
    /// Parse an `--output-format` value; `Err` names the valid ones.
    ///
    /// # Errors
    ///
    /// Any value other than `text` or `json`, human-readable.
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown output format {other:?} (expected text|json)"
            )),
        }
    }
}

/// One agent, one session, one prompt, driven to settlement — the
/// quiet face behind both one-shot flags (`-p`, and `--turn` with
/// `--output-format json`): narration goes to stderr, and the return
/// value is what belongs on stdout (the rendered report).
///
/// # Errors
///
/// Unavailable seams, refused agent creation, a turn that failed or
/// did not settle within [`crate::TURN_TIMEOUT`] — human-readable.
pub(crate) async fn one_shot(
    ctx: &cordis_core::Context,
    prompt: &str,
    format: OutputFormat,
) -> Result<String, String> {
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
    eprintln!("agent {} — turn starts", agent.id.0);

    let report = tokio::time::timeout(
        crate::TURN_TIMEOUT,
        driver.driver.run_turn(agent.id, &agent.session, prompt),
    )
    .await
    .map_err(|_| format!("turn did not settle within {:?}", crate::TURN_TIMEOUT))?
    .map_err(|error| format!("turn failed: {error:?}"))?;
    eprintln!(
        "turn {} settled: {} step(s), hit_step_limit={}",
        report.turn.0, report.steps, report.hit_step_limit
    );
    Ok(render(&report, format))
}

/// Render a settled report for stdout: the bare final text, or one
/// compact JSON object (the crate-local serializer's view — no
/// projection, no event summary).
#[must_use]
pub(crate) fn render(report: &TurnReport, format: OutputFormat) -> String {
    match format {
        OutputFormat::Text => report.final_text.clone(),
        OutputFormat::Json => {
            let view = ReportJson {
                final_text: &report.final_text,
                steps: report.steps,
                turn: report.turn.0,
                usage: report.usage,
            };
            serde_json::to_string(&view).expect("a report view always serializes")
        }
    }
}

/// The crate-local JSON view of a settled report. No provider usage
/// serializes as `"usage": null` — honest absence, never a zero.
#[derive(Serialize)]
struct ReportJson<'a> {
    final_text: &'a str,
    steps: usize,
    turn: u64,
    usage: Option<prax::contract::llm::TokenUsage>,
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use prax::BootStackBuilder;
    use prax::StackConfig;
    use prax::contract::llm::{
        AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
        TokenUsage,
    };

    use super::{OutputFormat, one_shot, render};
    use prax::contract::session::TurnId;
    use prax::contract::turn::TurnReport;

    fn boot_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("prax-print-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir print boot dir");
        dir
    }

    fn headless_config(dir: &Path) -> StackConfig {
        StackConfig {
            gateway: false,
            permissive: true,
            selector: false,
            workspace: dir.to_path_buf(),
            data_dir: dir.join("data"),
            port: 0,
            token: None,
        }
    }

    /// A scripted model: every attempt answers the same text and
    /// reports the same usage — enough seam for a one-shot turn, and
    /// the reported usage must travel into the JSON.
    struct ScriptedUsage {
        text: &'static str,
        usage: TokenUsage,
    }

    impl ModelClient for ScriptedUsage {
        fn complete<'a>(
            &'a self,
            _request: &'a LlmRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
        > {
            Box::pin(async move {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::Text {
                        text: self.text.to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: Some(self.usage),
                    chunks: Vec::new(),
                })
            })
        }
    }

    async fn scripted_stack(tag: &str, text: &'static str, usage: TokenUsage) -> prax::BootedStack {
        BootStackBuilder::new(headless_config(&boot_dir(tag)))
            .model_client(Arc::new(ScriptedUsage { text, usage }))
            .build()
            .await
            .expect("scripted print boot")
    }

    /// RED (p0b-usage-headless): `--print --output-format json` prints
    /// a stdout JSON object that parses and carries the final text —
    /// plus the steps, the turn number, and the provider usage. Red on
    /// the old code: no `-p`, no `--output-format`, no serializer.
    #[tokio::test]
    async fn print_json_parses_and_carries_the_final_text() {
        let stack = scripted_stack(
            "json",
            "scripted reply",
            TokenUsage {
                input: 10,
                output: 5,
                ..TokenUsage::default()
            },
        )
        .await;

        let printed = one_shot(&stack.ctx, "ping", OutputFormat::Json)
            .await
            .expect("one-shot turn settles");
        let parsed: serde_json::Value = serde_json::from_str(&printed).unwrap_or_else(|error| {
            panic!("stdout must parse as JSON ({error}): {printed}");
        });
        assert_eq!(
            parsed["final_text"], "scripted reply",
            "the final text is the model's answer: {printed}"
        );
        assert_eq!(parsed["steps"], 1, "one scripted step: {printed}");
        assert_eq!(parsed["turn"], 1, "the first turn: {printed}");
        assert_eq!(
            parsed["usage"]["input"], 10,
            "the provider usage travels: {printed}"
        );
        assert_eq!(parsed["usage"]["output"], 5, "completion tokens: {printed}");

        stack.host.shutdown().await.expect("clean teardown");
    }

    /// Text mode prints the bare final text — nothing else on stdout.
    #[tokio::test]
    async fn print_text_is_the_bare_final_text() {
        let stack = scripted_stack(
            "text",
            "plain answer",
            TokenUsage {
                input: 3,
                output: 2,
                ..TokenUsage::default()
            },
        )
        .await;

        let printed = one_shot(&stack.ctx, "ping", OutputFormat::Text)
            .await
            .expect("one-shot turn settles");
        assert_eq!(
            printed, "plain answer",
            "text mode prints exactly the final text"
        );

        stack.host.shutdown().await.expect("clean teardown");
    }

    /// A provider that reported no usage serializes as `"usage": null`
    /// — honest absence, never a fabricated zero.
    #[test]
    fn json_render_keeps_null_usage_when_none() {
        let report = TurnReport {
            turn: TurnId(2),
            steps: 1,
            final_text: "done".to_owned(),
            hit_step_limit: false,
            usage: None,
        };
        let printed = render(&report, OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&printed).expect("parses");
        assert!(
            parsed["usage"].is_null(),
            "no reported usage stays null: {printed}"
        );
        assert_eq!(parsed["turn"], 2);
        assert_eq!(parsed["final_text"], "done");
    }

    /// An unknown `--output-format` value is refused with the valid
    /// choices named — never silently treated as text.
    #[test]
    fn unknown_output_format_is_refused() {
        let error = OutputFormat::parse("yaml").expect_err("yaml is not a format");
        assert!(
            error.contains("text") && error.contains("json"),
            "the error names the valid choices: {error}"
        );
        assert_eq!(OutputFormat::parse("text"), Ok(OutputFormat::Text));
        assert_eq!(OutputFormat::parse("json"), Ok(OutputFormat::Json));
    }
}
